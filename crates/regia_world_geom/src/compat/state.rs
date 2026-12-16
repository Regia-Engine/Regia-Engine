// SPDX-License-Identifier: MPL-2.0

//! The tunnel arm of a lockstep sim: the config flag, the one surface query a body asks
//! ([`TunnelsState::support`], [`TunnelsState::move_floor`]), the walls and lid that confine it, the rock
//! between two points, and the nav overlay.
//!
//! Mesh collision and the column query live in [`crate::compat::mesh`] and [`crate::compat::surface`].
//! This module owns the config flag (default off) and the helpers that bind the hull disc radius
//! [`UNIT_COLLISION_RADIUS_M`].

use std::sync::Arc;

use regia_detsim::float::{det_clamp, det_max, det_min};
use regia_detsim::math;
use regia_phys_core::query::floor::{FloorQuery, FloorSample as PhysFloorSample, GroundRule};

use crate::compat::ground::{
    CompatFloorQuery, GroundSupport, HULL_FIT_M, phys_to_compat_floor, query_ground,
};
use crate::compat::layout::{CrawlwayVolume, SampledLayout, TunnelLayout};
use crate::compat::mesh::{
    TunnelCollisionMesh, TunnelNavOverlay, clamp_altitude_under_ceiling, separate_disc_from_walls,
    separate_disc_from_walls_band,
};
use crate::compat::pack::TunnelsFile;
use crate::compat::sampler::{FloorSample, FloorSurface, TerrainSampler, sample_floor};
pub use crate::compat::surface::BODY_REACH_M;
use crate::compat::surface::column;

/// Unit collision radius, meters: the hull disc the walls push and the lid caps.
pub const UNIT_COLLISION_RADIUS_M: f32 = 2.5;

/// The step a body on foot walks up, meters, read by [`floor_with_skylight_prop`].
/// The on-foot module uses the same value.
pub const PILOT_STEP_M: f32 = 0.55;

/// Config flag `tunnels`, default off: heightfield only until a host arms a map.
pub const TUNNELS_DEFAULT: bool = false;

/// Why a hull size, or a hull's box, passed to the compat rules is not usable (ADR-14351).
/// [`Self::code`] is the code a host reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HullSizeErrorKind {
    /// A radius, a passage width, a hull box centre component, a yaw or a half extent is NaN or
    /// infinite (`not_finite`).
    NotFinite,
    /// The hull radius is zero or negative (`radius_not_positive`): a hull's collision disc has a size.
    RadiusNotPositive,
    /// A hull box half extent, or the widest passage, is negative (`negative_size`).
    NegativeSize,
}

impl HullSizeErrorKind {
    /// Every kind, in the order the validators check them.
    pub const ALL: [HullSizeErrorKind; 3] = [
        HullSizeErrorKind::NotFinite,
        HullSizeErrorKind::RadiusNotPositive,
        HullSizeErrorKind::NegativeSize,
    ];

    /// The error code: lowercase ascii, documented in `book/agents/world-geometry-compat.md`.
    pub const fn code(self) -> &'static str {
        match self {
            HullSizeErrorKind::NotFinite => "not_finite",
            HullSizeErrorKind::RadiusNotPositive => "radius_not_positive",
            HullSizeErrorKind::NegativeSize => "negative_size",
        }
    }
}

/// The size contract of [`hull_fits_passage`], [`passage_hold_xz`], [`TunnelsState::confine_passage`]
/// and [`crate::compat::hover_ground::PassageHold`]: `radius` finite and positive, `passage_max_m`
/// finite and non-negative (a passage of width 0 admits no hull). `Err` names the first kind the
/// pair breaks, in the order of [`HullSizeErrorKind::ALL`]. Call it when a hull's size is loaded,
/// never per tick.
pub fn validate_hull_size(radius: f32, passage_max_m: f32) -> Result<(), HullSizeErrorKind> {
    if !radius.is_finite() || !passage_max_m.is_finite() {
        return Err(HullSizeErrorKind::NotFinite);
    }
    if radius <= 0.0 {
        return Err(HullSizeErrorKind::RadiusNotPositive);
    }
    if passage_max_m < 0.0 {
        return Err(HullSizeErrorKind::NegativeSize);
    }
    Ok(())
}

/// True when a collision disc of `radius` can stand in a passage whose widest span is
/// `passage_max_m`: its diameter is no wider than the passage.
///
/// A size outside the contract of [`validate_hull_size`] (a NaN, an infinity, a zero or negative
/// radius, a negative passage) never fits: a hull of unknown size is held at every mouth and never
/// dragged in.
#[inline]
pub fn hull_fits_passage(radius: f32, passage_max_m: f32) -> bool {
    validate_hull_size(radius, passage_max_m).is_ok() && radius * 2.0 <= passage_max_m
}

/// Where a hull too wide for the passage goes when the floor under it is a tunnel floor.
///
/// `None` means the hull fits ([`hull_fits_passage`]) or the floor is open ground: the caller
/// leaves it where it is. `Some` is the plan position to hold: the last position, or the current
/// one on a first tick (no last position), so the hull is never dragged further into the rock.
/// A size outside the contract of [`validate_hull_size`] never fits, so it is held.
pub fn passage_hold_xz(
    radius: f32,
    passage_max_m: f32,
    on_passage_floor: bool,
    pos_xz: [f32; 2],
    last_xz: Option<[f32; 2]>,
) -> Option<[f32; 2]> {
    if hull_fits_passage(radius, passage_max_m) || !on_passage_floor {
        return None;
    }
    Some(last_xz.unwrap_or(pos_xz))
}

/// A body whose feet are this far under the outdoor ground line is below it (a classification
/// for the camera and the audit in an open cut, not a floor choice).
pub const UNDERGROUND_M: f32 = 1.0;

/// True when the config flag is on **and** a collision mesh is present.
/// Flag-off or missing mesh keeps floor sampling on the heightfield.
pub fn tunnels_arm_active(enabled: bool, mesh: Option<&TunnelCollisionMesh>) -> bool {
    enabled && mesh.is_some()
}

/// Sim-side tunnel arm state. The mesh is stored beside the heightfield.
///
/// `N` is the host's tunnel navmesh type (spec 121 § 4.2, the [`TunnelNavBake`] seam); `()` for a host
/// that links no navmesh (a headless server without the nav crate).
#[derive(Debug)]
pub struct TunnelsState<N = ()> {
    /// When false (default), `sample_floor` never claims [`FloorSurface::TunnelFloor`].
    pub enabled: bool,
    /// The collision mesh (every mesh layer), when the map has one.
    pub mesh: Option<TunnelCollisionMesh>,
    /// The nav overlay baked from the mesh.
    pub nav: Option<TunnelNavOverlay>,
    /// The spline description the mesh was built from ([`crate::compat::layout`]), sampled.
    /// The pathing layer reads its centrelines and portals. `None` for hand-built meshes.
    pub layout: Option<Arc<MapTunnels>>,
    /// Pilot-only crawlways. Empty unless the layout lists some, or a surface
    /// map loaded a standalone volume list. Not part of the collision mesh.
    pub crawlways: Vec<CrawlwayVolume>,
    /// The host's navmesh with tunnel corridors (built from the same sampled centrelines by
    /// [`TunnelNavBake::bake`]), linked to the surface navmesh at each mouth. `None` when the map
    /// has no terrain, the bake failed, or the host bakes none.
    pub navmesh: Option<Arc<N>>,
}

impl<N> Clone for TunnelsState<N> {
    fn clone(&self) -> Self {
        Self {
            enabled: self.enabled,
            mesh: self.mesh.clone(),
            nav: self.nav.clone(),
            layout: self.layout.clone(),
            crawlways: self.crawlways.clone(),
            navmesh: self.navmesh.clone(),
        }
    }
}

impl<N> Default for TunnelsState<N> {
    fn default() -> Self {
        Self {
            enabled: false,
            mesh: None,
            nav: None,
            layout: None,
            crawlways: Vec::new(),
            navmesh: None,
        }
    }
}

/// Bakes the host's tunnel navmesh beside the collision mesh (spec 121 § 4.2 and § 4.3; implemented by
/// the nav crate). The collision mesh never depends on it.
pub trait TunnelNavBake {
    /// The navmesh type.
    type Mesh;
    /// Bakes it, or `None` without a terrain (no surface to link to) or when the bake fails.
    fn bake(&self, sampled: &SampledLayout, terrain: Option<&TerrainSampler>) -> Option<Arc<Self::Mesh>>;
}

/// The [`TunnelNavBake`] of a host that links no navmesh: it bakes nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoNavBake;

impl TunnelNavBake for NoNavBake {
    type Mesh = ();
    fn bake(&self, _sampled: &SampledLayout, _terrain: Option<&TerrainSampler>) -> Option<Arc<()>> {
        None
    }
}

/// A map's tunnel description and its sampled centrelines.
#[derive(Debug, Clone, PartialEq)]
pub struct MapTunnels {
    /// The spline description.
    pub layout: TunnelLayout,
    /// Its sampled centrelines.
    pub sampled: SampledLayout,
}

/// The drawn rubble under a skylight (a `*_skylight` ground patch) as an on-foot prop: its top at
/// `(x, z)`, for the walker's step rule (`pilot_collide::accept_support`), like a deck or a crate
/// on the set-piece grid. It is not part of the surface query: hulls ride the tunnel floor under
/// it. `None` outside every skylight patch. The host's `pilot_floor_y` and the shell's foot
/// planter both read it, so they stand a walker on the same rock.
pub fn skylight_prop_top(terrain: Option<&TerrainSampler>, x: f32, z: f32) -> Option<f32> {
    let terrain = terrain?;
    terrain.shaft_at(x, z).then(|| terrain.height_at_world(x, z))
}

/// A walker's floor with the skylight rubble prop under it: `floor` raised to the prop's top when
/// that top is no more than one step over the feet. There is no step-down limit: a walker who
/// steps off a higher rock lands on the rubble under it, not on the tunnel floor under that (as
/// before T3, when the rubble was a floor candidate of the old query).
pub fn floor_with_skylight_prop(
    terrain: Option<&TerrainSampler>,
    x: f32,
    z: f32,
    feet_y: f32,
    floor: f32,
) -> f32 {
    match skylight_prop_top(terrain, x, z) {
        Some(top) if top <= feet_y + PILOT_STEP_M + 0.02 && top > floor => top,
        _ => floor,
    }
}

/// How far under a camera a mesh floor still counts as the floor it keeps clear of (a camera
/// constant, not a floor choice: the body's own floor is [`TunnelsState::move_floor`]).
pub const CAMERA_FLOOR_REACH_M: f32 = 12.0;

fn span_floor_in_camera_reach(floor_y: f32, y: f32) -> bool {
    floor_y <= y + 0.5 && floor_y >= y - CAMERA_FLOOR_REACH_M
}

/// Radar through rock: a unit underground and one on the
/// surface see each other on radar only inside this range. A fixture value: the unlit range
/// [`TunnelsState::rock_hidden`] and [`TunnelsState::rock_hidden_lit`] pass to
/// [`TunnelsState::rock_hidden_within`]; a host with its own range calls that directly.
pub const ROCK_RADAR_M: f32 = 150.0;

impl<N> TunnelsState<N> {
    /// The tunnels off: no mesh, the heightfield only.
    pub fn disabled() -> Self {
        Self {
            enabled: TUNNELS_DEFAULT,
            mesh: None,
            nav: None,
            layout: None,
            crawlways: Vec::new(),
            navmesh: None,
        }
    }

    /// A hand-built mesh (no layout), its nav overlay baked.
    pub fn with_mesh(enabled: bool, mesh: TunnelCollisionMesh) -> Self {
        let nav = TunnelNavOverlay::bake(&mesh);
        Self {
            enabled,
            mesh: Some(mesh),
            nav: Some(nav),
            layout: None,
            crawlways: Vec::new(),
            navmesh: None,
        }
    }

    /// The map's tunnels, armed from a layout supplied by the host's registry. No navmesh is baked;
    /// see [`Self::for_layout_with_nav`].
    pub fn for_layout(layout: TunnelLayout, terrain: Option<&TerrainSampler>) -> Self {
        Self::from_layout(layout, terrain)
    }

    /// [`Self::for_layout`] with the host's navmesh bake.
    pub fn for_layout_with_nav(
        layout: TunnelLayout,
        terrain: Option<&TerrainSampler>,
        nav: &impl TunnelNavBake<Mesh = N>,
    ) -> Self {
        Self::from_layout_with_nav(layout, terrain, nav)
    }

    /// The tunnels armed from a spline description, sampled over `terrain`. No navmesh is baked; see
    /// [`Self::from_layout_with_nav`].
    pub fn from_layout(layout: TunnelLayout, terrain: Option<&TerrainSampler>) -> Self {
        Self::from_layout_baking(layout, terrain, |_, _| None)
    }

    /// [`Self::from_layout`] with the host's navmesh bake.
    pub fn from_layout_with_nav(
        layout: TunnelLayout,
        terrain: Option<&TerrainSampler>,
        nav: &impl TunnelNavBake<Mesh = N>,
    ) -> Self {
        Self::from_layout_baking(layout, terrain, |sampled, terrain| nav.bake(sampled, terrain))
    }

    fn from_layout_baking(
        layout: TunnelLayout,
        terrain: Option<&TerrainSampler>,
        bake_navmesh: impl FnOnce(&SampledLayout, Option<&TerrainSampler>) -> Option<Arc<N>>,
    ) -> Self {
        let crawlways = layout.crawlways.clone();
        let sampled = layout.sample(terrain);
        // T3: the support floors are welded to the terrain once, here.
        let mesh = TunnelCollisionMesh::new(sampled.triangles(&layout.openings, terrain)).welded(terrain);
        let mut state = Self::with_mesh(true, mesh);
        state.navmesh = bake_navmesh(&sampled, terrain);
        state.layout = Some(Arc::new(MapTunnels { layout, sampled }));
        state.crawlways = crawlways;
        state
    }

    /// The map's tunnels armed from the one baked file (`tunnels.json`, in the
    /// host's baked-tunnel format; [`crate::compat::pack`]): its `sampled` block builds the collision
    /// mesh without re-sampling the splines, and its `layout` is the description
    /// the pathing layer reads. Byte-identical to [`Self::from_layout`] when
    /// the file is the current export (the one-bake guarantee, proven by
    /// `switchbacks_baked_file_builds_the_byte_identical_sim`). No navmesh is baked; see
    /// [`Self::from_baked_with_nav`].
    pub fn from_baked(file: &TunnelsFile, terrain: &TerrainSampler) -> Self {
        Self::from_baked_baking(file, terrain, |_, _| None)
    }

    /// [`Self::from_baked`] with the host's navmesh bake.
    pub fn from_baked_with_nav(
        file: &TunnelsFile,
        terrain: &TerrainSampler,
        nav: &impl TunnelNavBake<Mesh = N>,
    ) -> Self {
        Self::from_baked_baking(file, terrain, |sampled, terrain| nav.bake(sampled, terrain))
    }

    fn from_baked_baking(
        file: &TunnelsFile,
        terrain: &TerrainSampler,
        bake_navmesh: impl FnOnce(&SampledLayout, Option<&TerrainSampler>) -> Option<Arc<N>>,
    ) -> Self {
        let mesh = file.collision_mesh(terrain).welded(Some(terrain));
        let mut state = Self::with_mesh(true, mesh);
        state.navmesh = bake_navmesh(&file.sampled, Some(terrain));
        state.layout = Some(Arc::new(MapTunnels {
            layout: file.layout.clone(),
            sampled: file.sampled.clone(),
        }));
        state.crawlways = file.layout.crawlways.clone();
        state
    }

    fn armed_mesh(&self) -> Option<&TunnelCollisionMesh> {
        if self.enabled { self.mesh.as_ref() } else { None }
    }

    /// Build a [`CompatFloorQuery`] implementing `regia_phys_core::query::floor::FloorQuery` over
    /// `terrain` and this tunnel state's armed mesh (if enabled).
    #[inline]
    #[must_use]
    pub fn floor_query<'a>(&'a self, terrain: Option<&'a TerrainSampler>) -> CompatFloorQuery<'a> {
        CompatFloorQuery::new(terrain, self.armed_mesh())
    }

    /// Unified [`FloorQuery::floor_under`] at `(x, z)` and height `y`.
    #[inline]
    #[must_use]
    pub fn floor_under(
        &self,
        terrain: Option<&TerrainSampler>,
        xz: [f32; 2],
        y: f32,
    ) -> Option<PhysFloorSample> {
        self.floor_query(terrain).floor_under(xz, y)
    }

    /// Unified [`FloorQuery::floor_with_rule`] dispatching [`GroundRule::Layered`] vs
    /// [`GroundRule::RawGrid`].
    #[inline]
    #[must_use]
    pub fn floor_with_rule(
        &self,
        terrain: Option<&TerrainSampler>,
        xz: [f32; 2],
        y: f32,
        rule: GroundRule,
    ) -> Option<PhysFloorSample> {
        self.floor_query(terrain).floor_with_rule(xz, y, rule)
    }

    /// T3, the one query: the surface under the point
    /// `(x, y, z)` and the ceiling over it, from the column of the terrain and every mesh layer
    /// ([`crate::compat::surface`]). Disarmed (flag off or no mesh), the floor is the outdoor
    /// heightfield and there is no ceiling. A pure function of the point: no history.
    pub fn support(&self, terrain: Option<&TerrainSampler>, x: f32, z: f32, y: f32) -> GroundSupport {
        query_ground(terrain, self.armed_mesh(), x, z, y)
    }

    /// [`Self::support`] for a body whose origin (a hull's hover point, a pilot's feet) is at
    /// `body_y`: asked at its waist, [`BODY_REACH_M`] over the origin.
    pub fn body_support(
        &self,
        terrain: Option<&TerrainSampler>,
        x: f32,
        z: f32,
        body_y: f32,
    ) -> GroundSupport {
        self.support(terrain, x, z, body_y + BODY_REACH_M)
    }

    /// The floor under a body whose origin is at `body_y`: [`Self::body_support`]'s floor. Hover
    /// hulls, pilots on foot, shells and the AI all stand on this one answer.
    pub fn move_floor(&self, terrain: Option<&TerrainSampler>, x: f32, z: f32, body_y: f32) -> FloorSample {
        self.body_support(terrain, x, z, body_y).floor
    }

    /// The floor a body is placed on at `(x, z)` with no height of its own yet (a nav beacon, a
    /// landing, a build site): the highest mesh span a hull fits in, else the outdoor ground.
    /// Routed through [`FloorQuery::rest_floor`] with every bit unchanged.
    pub fn place_floor(&self, terrain: Option<&TerrainSampler>, x: f32, z: f32) -> FloorSample {
        match self.floor_query(terrain).rest_floor([x, z], 0.0, HULL_FIT_M) {
            Some(sample) => phys_to_compat_floor(x, z, sample),
            None => sample_floor(terrain, x, z, 0.0, FloorSurface::Heightfield),
        }
    }

    /// The sim floor nearest height `y` at `(x, z)`, over every layer: the terrain or a mesh floor.
    /// The set-piece grid uses it to tell a drawn floor that is the sim's own from a deck over it.
    /// Routed through [`FloorQuery::nearest_floor`] with every bit unchanged.
    pub fn nearest_floor(&self, terrain: Option<&TerrainSampler>, x: f32, z: f32, y: f32) -> f32 {
        self.floor_query(terrain)
            .nearest_floor([x, z], y)
            .map_or(0.0, |s| s.y)
    }

    /// Walls and lid for a body at `pos` standing on `floor_y`, with a disc of `radius`: in a mesh
    /// span (a covered gallery or an open cut) the walls at its own height push its disc out, and
    /// the lid of its span caps its centre [`UNIT_COLLISION_RADIUS_M`] under the rock. `None` when
    /// the body is on open ground or the tunnels are off. Host and client both run it, so the
    /// predicted hull meets the same rock as the host's.
    pub fn confine(
        &self,
        terrain: Option<&TerrainSampler>,
        pos: [f32; 3],
        floor_y: f32,
        radius: f32,
    ) -> Option<[f32; 3]> {
        let radius = det_clamp(radius, 0.3, 6.0);
        self.confine_disc(terrain, pos, floor_y, radius, [0.5, 2.0], UNIT_COLLISION_RADIUS_M)
    }

    /// The walls and lid of [`Self::confine`] with the disc radius and the band taken as given: the
    /// one confine both [`Self::confine`] and the disc wall push mover
    /// ([`crate::compat::wall_push::DiscWallPush`]) run.
    ///
    /// In order: `None` when the tunnels are off, or the body's span (asked at its waist) has neither
    /// a tunnel floor nor a lid; the disc of `radius` is pushed off the walls whose height meets
    /// `floor_y + band_m[0] ..= max(pos.y, floor_y) + band_m[1]`; then, where the walls left it, the
    /// lid of the span caps the centre `lid_gap_m` under the rock (never under `floor_y`) unless the
    /// body is over the lid. `radius` is used as given: the caller clamps it.
    pub fn confine_disc(
        &self,
        terrain: Option<&TerrainSampler>,
        pos: [f32; 3],
        floor_y: f32,
        radius: f32,
        band_m: [f32; 2],
        lid_gap_m: f32,
    ) -> Option<[f32; 3]> {
        let mesh = self.armed_mesh()?;
        let span = self.body_support(terrain, pos[0], pos[2], pos[1]);
        if span.floor.surface != FloorSurface::TunnelFloor && span.ceiling.is_none() {
            return None;
        }
        let [x, z] = separate_disc_from_walls_band(
            mesh,
            pos[0],
            pos[2],
            radius,
            floor_y + band_m[0],
            det_max(pos[1], floor_y) + band_m[1],
        );
        // The lid of the span the body is in where the walls left it. A body over the lid (falling
        // in through a skylight shaft, where there is no ground over the tube) is not pulled under it.
        let y = match self.body_support(terrain, x, z, pos[1]).ceiling {
            Some(lid) if pos[1] <= lid => det_max(det_min(pos[1], lid - lid_gap_m), floor_y),
            _ => pos[1],
        };
        Some([x, y, z])
    }

    /// [`Self::confine`] with a passage size: a hull whose diameter is wider than `passage_max_m`
    /// ([`hull_fits_passage`]), or whose size is outside the contract of [`validate_hull_size`], is
    /// left unconfined (`None`) instead of having its disc clamped to 6 m. Clamping a hull many times
    /// the passage width to a 6 m disc would push its centre into the rock; the caller holds it at
    /// its last position ([`passage_hold_xz`]) instead. A hull that fits is confined exactly as
    /// [`Self::confine`] does it: this is one fit test in front of that call.
    pub fn confine_passage(
        &self,
        terrain: Option<&TerrainSampler>,
        pos: [f32; 3],
        floor_y: f32,
        radius: f32,
        passage_max_m: f32,
    ) -> Option<[f32; 3]> {
        if !hull_fits_passage(radius, passage_max_m) {
            return None;
        }
        self.confine(terrain, pos, floor_y, radius)
    }

    /// True when the body at `pos` is in a covered gallery: in a mesh span with rock over it.
    pub fn underground(&self, pos: [f32; 3]) -> bool {
        let Some(mesh) = self.armed_mesh() else {
            return false;
        };
        let waist = pos[1] + BODY_REACH_M;
        column(None, Some(mesh), pos[0], pos[2])
            .spans()
            .iter()
            .any(|span| {
                span.floor.surface == FloorSurface::TunnelFloor
                    && span.floor.point[1] <= waist
                    && span.ceiling.is_some_and(|lid| lid > pos[1])
            })
    }

    /// A body whose feet are at `feet` is in the tunnel system below the outdoor ground: in a covered
    /// gallery, or in an open cut under the ground line. The outdoor surface over it is not its floor
    /// and not the camera's.
    pub fn below_ground_at(&self, terrain: Option<&TerrainSampler>, feet: [f32; 3]) -> bool {
        if self.armed_mesh().is_none() {
            return false;
        }
        let span = self.body_support(terrain, feet[0], feet[2], feet[1]);
        if span.ceiling.is_some() {
            return true;
        }
        let ground = sample_floor(terrain, feet[0], feet[2], feet[1], FloorSurface::Heightfield).point[1];
        span.floor.surface == FloorSurface::TunnelFloor && feet[1] < ground - UNDERGROUND_M
    }

    /// The mesh floor a camera at `(x, y, z)` keeps clear of: the highest one at or under it (half a
    /// metre of grace for an eye already sunk into it) and no more than [`CAMERA_FLOOR_REACH_M`]
    /// below it, so a camera on the plain is not held by the tube 30 m under it. `None` when there
    /// is none there, or the tunnels are off.
    pub fn camera_floor(&self, x: f32, z: f32, y: f32) -> Option<f32> {
        let mesh = self.armed_mesh()?;
        column(None, Some(mesh), x, z)
            .spans()
            .iter()
            .rev()
            .filter(|span| span.floor.surface == FloorSurface::TunnelFloor)
            .map(|span| span.floor.point[1])
            .find(|fy| span_floor_in_camera_reach(*fy, y))
    }

    /// The mesh spans at `(x, z)`, bottom up, as `(floor, lid)`: what the camera tests an eye
    /// against. Empty off the mesh layers or with the tunnels off. Allocates (camera only, never a
    /// tick path).
    pub fn mesh_spans(&self, x: f32, z: f32) -> Vec<(f32, Option<f32>)> {
        let Some(mesh) = self.armed_mesh() else {
            return Vec::new();
        };
        column(None, Some(mesh), x, z)
            .spans()
            .iter()
            .filter(|span| span.floor.surface == FloorSurface::TunnelFloor)
            .map(|span| (span.floor.point[1], span.ceiling))
            .collect()
    }

    /// Pull a camera eye in along `pivot -> eye` until it is `margin` clear of the walls and lids
    /// between them. Floors are not tested here. Unchanged when the tunnels are off or the way is clear.
    pub fn camera_clip(&self, pivot: [f32; 3], eye: [f32; 3], margin: f32) -> [f32; 3] {
        let Some(mesh) = self.armed_mesh() else {
            return eye;
        };
        let Some(t) = mesh.segment_blocker(pivot, eye) else {
            return eye;
        };
        let d = [eye[0] - pivot[0], eye[1] - pivot[1], eye[2] - pivot[2]];
        let len = math::sqrt(d[0] * d[0] + d[1] * d[1] + d[2] * d[2]);
        let keep = det_max(t * len - margin, 0.0) / det_max(len, 1e-6);
        [
            pivot[0] + d[0] * keep,
            pivot[1] + d[1] * keep,
            pivot[2] + d[2] * keep,
        ]
    }

    /// Fraction (0..1) along `from -> to` where the segment first crosses covered rock: a tunnel lid, or a wall
    /// with a lid over the hit (rock between a body on the canyon floor and one in the tube under it). The walls
    /// of an open cut do not count: the drawn trench is 2-4x wider than the sim's, so a shot out of a mouth
    /// trench must not stop on them. `None` when the way is clear or the tunnels are off.
    pub fn rock_between(&self, from: [f32; 3], to: [f32; 3]) -> Option<f32> {
        let mesh = self.armed_mesh()?;
        let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
        let mut start = 0.0f32;
        for _ in 0..4 {
            let a = [
                from[0] + d[0] * start,
                from[1] + d[1] * start,
                from[2] + d[2] * start,
            ];
            let t = start + (1.0 - start) * mesh.segment_blocker(a, to)?;
            let hit = [from[0] + d[0] * t, from[1] + d[1] * t, from[2] + d[2] * t];
            if mesh.ceiling_above(hit[0], hit[2], hit[1] - 0.1).is_some() {
                return Some(t);
            }
            start = det_min(t + 1.0e-3, 1.0);
        }
        None
    }

    /// Rock between two bodies hides one from the other's radar: exactly one of them is in a
    /// covered gallery and they are more than [`ROCK_RADAR_M`] apart. Allies are never hidden
    /// (the caller checks the teams).
    pub fn rock_hidden(&self, viewer: [f32; 3], target: [f32; 3]) -> bool {
        self.rock_hidden_lit(viewer, target, false, ROCK_RADAR_M)
    }

    /// [`Self::rock_hidden`], honoring a lit target (lamps, a flare, a live
    /// ping). Light shows through rock at `rock_radar_lit_m` (the host's lit range; spec 121 § 4.2 seam)
    /// instead of [`ROCK_RADAR_M`]. The lit bit comes from the host's light rules.
    pub fn rock_hidden_lit(
        &self,
        viewer: [f32; 3],
        target: [f32; 3],
        target_lit: bool,
        rock_radar_lit_m: f32,
    ) -> bool {
        let range = if target_lit {
            rock_radar_lit_m
        } else {
            ROCK_RADAR_M
        };
        self.rock_hidden_within(viewer, target, range)
    }

    /// Rock hides `target` from `viewer` past `range_m`: the tunnels are armed, exactly one of the two is
    /// [`Self::underground`], and the squared distance `dx * dx + dy * dy + dz * dz` is over `range_m *
    /// range_m`. [`Self::rock_hidden`] and [`Self::rock_hidden_lit`] are this with their fixture ranges.
    pub fn rock_hidden_within(&self, viewer: [f32; 3], target: [f32; 3], range_m: f32) -> bool {
        if self.armed_mesh().is_none() {
            return false;
        }
        if self.underground(viewer) == self.underground(target) {
            return false;
        }
        let dx = viewer[0] - target[0];
        let dy = viewer[1] - target[1];
        let dz = viewer[2] - target[2];
        dx * dx + dy * dy + dz * dz > range_m * range_m
    }

    /// Push the hull disc out of gallery walls. Returns the XZ center.
    /// Disabled tunnels leave the center where it is.
    pub fn separate_from_walls(&self, x: f32, z: f32) -> [f32; 2] {
        if !self.enabled {
            return [x, z];
        }
        let Some(mesh) = self.mesh.as_ref() else {
            return [x, z];
        };
        separate_disc_from_walls(mesh, x, z, UNIT_COLLISION_RADIUS_M)
    }

    /// Keep the hull disc under the ceiling of the volume it is inside.
    pub fn clamp_altitude(&self, x: f32, y: f32, z: f32) -> f32 {
        if !self.enabled {
            return y;
        }
        clamp_altitude_under_ceiling(self.mesh.as_ref(), x, y, z, UNIT_COLLISION_RADIUS_M)
    }

    /// Next nav waypoint, or `None` when the overlay has no route.
    pub fn next_waypoint(&self, from: [f32; 3], goal: [f32; 3]) -> Option<[f32; 3]> {
        self.next_waypoint_for(from, goal, true)
    }

    /// `pilot` false skips building interiors. Tunnel decks stay available.
    pub fn next_waypoint_for(&self, from: [f32; 3], goal: [f32; 3], pilot: bool) -> Option<[f32; 3]> {
        if !self.enabled {
            return None;
        }
        self.nav.as_ref()?.next_waypoint_for(from, goal, pilot)
    }

    /// Deck under `pos` (0 = highest, 3 = fourth deck), when standing on one.
    pub fn depth_at(&self, pos: [f32; 3]) -> Option<u8> {
        if !self.enabled {
            return None;
        }
        self.nav.as_ref()?.depth_at(pos)
    }
}

/// Floor for place, slope and nav drops at `(x, z)`, a point with no height of its own: the
/// heightfield, or on a map with mesh layers the highest mesh span a hull fits in (T3,
/// [`TunnelsState::place_floor`]).
pub fn sample_place_floor<N>(
    tunnels: &TunnelsState<N>,
    terrain: Option<&TerrainSampler>,
    x: f32,
    z: f32,
) -> FloorSample {
    tunnels.place_floor(terrain, x, z)
}

/// Floor y for beacon drops and landings: [`sample_place_floor`]'s height.
pub fn nav_floor_y<N>(tunnels: &TunnelsState<N>, terrain: Option<&TerrainSampler>, x: f32, z: f32) -> f32 {
    sample_place_floor(tunnels, terrain, x, z).point[1]
}

/// Test fixtures for the T3 ground query: the real maps carry baked mouth patches
/// that sink the outdoor ground into each open cut, because the
/// stateless query takes the highest surface at or under the body. A fixture that
/// builds a bare heightfield over a tunnel layout has to carve the same trench.
#[cfg(test)]
pub(crate) mod test_support {
    #![expect(
        clippy::disallowed_methods,
        reason = "Test fixture arithmetic is outside the deterministic tick path (ADR-8167)."
    )]
    use super::TunnelsState;
    use crate::compat::sampler::TerrainSampler;
    use crate::compat::terrain_patch::TerrainPatch;

    /// `terrain` with each listed ramp's open cut (the segments with no rock over them)
    /// carved to the ramp floor, on 0.5 m cells, the way a baked mouth patch is.
    pub(crate) fn carve_open_cuts<N>(
        terrain: TerrainSampler,
        tunnels: &TunnelsState<N>,
        ramps: &[&str],
    ) -> TerrainSampler {
        let map = tunnels.layout.as_ref().expect("a layout");
        let mut patches = Vec::new();
        for id in ramps {
            let passage = map.sampled.passage(id).unwrap_or_else(|| panic!("{id} passage"));
            let half = passage.width_m * 0.5;
            let cuts: Vec<usize> = (0..passage.samples.len().saturating_sub(1))
                .filter(|i| !passage.covered.get(*i).copied().unwrap_or(true))
                .collect();
            if cuts.is_empty() {
                continue;
            }
            let pts: Vec<[f32; 3]> = cuts
                .iter()
                .flat_map(|i| [passage.samples[*i].p, passage.samples[*i + 1].p])
                .collect();
            let (mut x0, mut x1, mut z0, mut z1) = (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
            for p in &pts {
                x0 = x0.min(p[0]);
                x1 = x1.max(p[0]);
                z0 = z0.min(p[2]);
                z1 = z1.max(p[2]);
            }
            let spacing = 0.5f32;
            let origin = [x0 - half - 1.0, z0 - half - 1.0];
            let cols = ((x1 + half + 1.0 - origin[0]) / spacing).ceil() as usize + 1;
            let rows = ((z1 + half + 1.0 - origin[1]) / spacing).ceil() as usize + 1;
            let mut heights = Vec::with_capacity(cols * rows);
            for r in 0..rows {
                for c in 0..cols {
                    let (x, z) = (origin[0] + c as f32 * spacing, origin[1] + r as f32 * spacing);
                    // The nearest ramp segment decides: only a cell nearest an open-cut segment is carved,
                    // so the covered ramp keeps its rock (and its lid) over it.
                    let mut best: Option<(f32, f32, bool)> = None;
                    for i in 0..passage.samples.len() - 1 {
                        let (a, b) = (passage.samples[i].p, passage.samples[i + 1].p);
                        let (dx, dz) = (b[0] - a[0], b[2] - a[2]);
                        let len2 = (dx * dx + dz * dz).max(1e-6);
                        let t = (((x - a[0]) * dx + (z - a[2]) * dz) / len2).clamp(0.0, 1.0);
                        let (px, pz) = (a[0] + dx * t, a[2] + dz * t);
                        let d = ((x - px).powi(2) + (z - pz).powi(2)).sqrt();
                        if d <= half && best.is_none_or(|(bd, _, _)| d < bd) {
                            best = Some((
                                d,
                                a[1] + (b[1] - a[1]) * t,
                                !passage.covered.get(i).copied().unwrap_or(true),
                            ));
                        }
                    }
                    let base = terrain.height_at_world(x, z);
                    heights.push(match best {
                        Some((_, y, true)) => y.min(base),
                        _ => base,
                    });
                }
            }
            patches.push(TerrainPatch {
                id: format!("{id}_cut"),
                origin,
                spacing,
                cols,
                rows,
                heights,
            });
        }
        terrain.with_patches(patches)
    }
}
