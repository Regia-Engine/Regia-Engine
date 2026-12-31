// SPDX-License-Identifier: MPL-2.0

//! [`ColumnFloor`]: the column ground query of [`crate::compat`] as a
//! [`regia_phys_core::query::floor::FloorQuery`], with its sizes as [`ColumnFloorParams`], its
//! triangle index swappable for any [`TriIndex`], and two hooks: extra support shapes a body on
//! foot may stand on ([`SupportShapes`]) and a height added to the terrain floor
//! ([`GroundDelta`], craters and other ground edits).
//!
//! # The column
//!
//! At one XZ the query builds the column ([`crate::compat::surface::column`]): every free span,
//! bottom up, each a floor and the lowest lid over it. The steps, in order:
//!
//! 1. The outdoor floor is the heightfield at `(x, z)` (holes and patches applied), or `y = 0`
//!    with no terrain.
//! 2. The lids are the ceiling triangles over the point, in ascending triangle order (at most 16).
//! 3. Each support floor under the point (a floor triangle that is not trim, welded onto the
//!    terrain) adds a span, walked in ascending triangle order. A floor within 1 mm of one
//!    already in the column is the same floor: the first stands. A span's lid is the lowest lid
//!    more than 5 cm over its floor.
//! 4. An open mesh floor more than 1 mm under the terrain cuts it: the terrain is not a span.
//!    Otherwise the terrain is a span, lifted onto the lid of any lidded span it is inside (a
//!    skylight shaft leaves it out instead).
//!
//! A point at height `y` is in the span with the highest floor at or under `y`; of two equal
//! floors the terrain stands. A point over that span's lid is in rock: the nearer of the lid and
//! the next floor up decides, ties to the lower span. With no floor under `y` the lowest floor
//! over it answers.
//!
//! # The candidate index
//!
//! By default the mesh's own cell index picks the triangles of step 2 and 3
//! ([`CellTriIndex`] is the same index as a standalone [`TriIndex`]). [`ColumnFloor::with_index`]
//! takes any index instead, the BVH included: the query asks it for a box
//! [`CANDIDATE_PAD_M`] around the point and walks the answer sorted ascending, so every index that
//! finds the triangles over the point answers the same column bit for bit.

use core::fmt;

use regia_phys_core::geom::tri_index::TriIndex;
use regia_phys_core::query::floor::{
    FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample as PhysFloorSample, GroundRule,
};

use crate::compat::ground::{
    GroundSupport, count_roofs_above, outdoor_sample, phys_to_compat_floor, span_to_phys,
};
use crate::compat::hover_ground::GroundDelta;
use crate::compat::mesh::{TunnelCollisionMesh, TunnelTriangle};
use crate::compat::sampler::{FloorSample, FloorSurface, TerrainSampler};
use crate::compat::surface::{Column, column, column_from};

pub use crate::compat::mesh::CellTriIndex;

/// Candidate triangle ids of one indexed column query: the mesh triangles and the support floors
/// the caller's index returned around the point.
struct CandidateScratch {
    near: Vec<u32>,
    support: Vec<u32>,
}

thread_local! {
    /// One scratch per thread, kept between queries, so a warm indexed query allocates nothing.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static CANDIDATE_SCRATCH: core::cell::RefCell<CandidateScratch> = const {
        core::cell::RefCell::new(CandidateScratch {
            near: Vec::new(),
            support: Vec::new(),
        })
    };
}

/// The column at `(x, z)` from the candidates `index` returns around the point, gathered into
/// `near` and `support` (cleared first), ascending.
fn indexed_column(
    mesh: &TunnelCollisionMesh,
    index: CandidateIndex<'_>,
    terrain: Option<&TerrainSampler>,
    x: f32,
    z: f32,
    near: &mut Vec<u32>,
    support: &mut Vec<u32>,
) -> Column {
    mesh.triangle_ids(index.triangles, x, z, CANDIDATE_PAD_M, near);
    mesh.support_ids(index.support, x, z, CANDIDATE_PAD_M, support);
    let floors = mesh.support_floors();
    column_from(
        terrain,
        x,
        z,
        near.iter().map(|id| &mesh.triangles[*id as usize]),
        support.iter().map(|id| &floors[*id as usize]),
    )
}

/// Half side of the XZ box a [`ColumnFloor`] with its own index asks for around the query point,
/// metres. Wider than the floor test's tolerance (a point a hair outside a triangle's edge still
/// lands on it), so every triangle the point can land on is a candidate.
pub const CANDIDATE_PAD_M: f32 = 0.01;

/// The sizes of a [`ColumnFloor`].
///
/// [`Default`] is Regia's own set for a human-scale body on foot or a small vehicle. A host
/// replaying another engine's ground keeps that engine's numbers by setting every field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnFloorParams {
    /// Least clearance under a lid for a mesh floor to carry a placed or spawned body, metres
    /// ([`ColumnFloor::place_floor`], [`ColumnFloor::place_sample`]).
    pub hull_fit_m: f32,
    /// Largest floor change between two ticks a body may see, millimetres
    /// ([`ColumnFloor::step_ok`]).
    pub step_bound_mm: i32,
    /// A support floor vertex up to this far over the terrain is put on it when the mesh is
    /// built ([`ColumnFloorParams::build_mesh`]), metres.
    pub weld_m: f32,
    /// A narrow floor strip lying within this height of another floor is trim, not support,
    /// metres ([`ColumnFloorParams::build_mesh`]).
    pub trim_m: f32,
    /// A floor strip narrower than this across (in plan) can be trim, metres.
    pub trim_width_m: f32,
    /// How far over its origin a body asks for its floor (a hull's hover point, the feet),
    /// metres ([`ColumnFloor::body_floor`]).
    pub reach_m: f32,
    /// How far under the outdoor ground an open passage floor must be for a body on it to be
    /// below the surface, metres ([`ColumnFloor::below_surface`]).
    pub below_surface_m: f32,
    /// Side of the mesh's cell index buckets, metres ([`ColumnFloorParams::build_mesh`],
    /// [`CellTriIndex::build`]).
    pub cell_m: f32,
    /// Extra pad a wall triangle is filed with in the cell index, metres.
    pub wall_pad_m: f32,
    /// Highest a support shape's top may be over the feet for a body on foot to step onto it,
    /// metres ([`ColumnFloor::floor_with_support`]).
    pub support_step_m: f32,
    /// Slack added to [`ColumnFloorParams::support_step_m`], metres.
    pub support_slack_m: f32,
    /// Whether the moving floor ([`ColumnFloor::move_floor_y`]) reads the layered column or the
    /// raw heightfield.
    pub ground_rule: GroundRule,
}

impl Default for ColumnFloorParams {
    /// Regia's set: 2 m headroom to place a body (a standing human with head room), a 40 mm step
    /// bound (under a stair riser's smallest common height), a 0.1 m weld and a 0.4 m trim
    /// height over 1.5 m wide strips (a kerb or a lip, not a walkway), the floor asked 1 m over
    /// the origin (waist height), 1.5 m under the ground counting as below the surface, 8 m index
    /// buckets with 4 m wall pads, a 0.5 m step onto support shapes with 2 cm slack, and the
    /// layered ground rule.
    fn default() -> Self {
        Self {
            hull_fit_m: 2.0,
            step_bound_mm: 40,
            weld_m: 0.1,
            trim_m: 0.4,
            trim_width_m: 1.5,
            reach_m: 1.0,
            below_surface_m: 1.5,
            cell_m: 8.0,
            wall_pad_m: 4.0,
            support_step_m: 0.5,
            support_slack_m: 0.02,
            ground_rule: GroundRule::Layered,
        }
    }
}

impl ColumnFloorParams {
    /// Fixture values: the sizes the compat ground in [`crate::compat`] was built with, under
    /// which a [`ColumnFloor`] answers that ground's column queries bit for bit. The moving floor
    /// ([`ColumnFloor::move_floor_y`]) reads the raw heightfield ([`GroundRule::RawGrid`]), so on a
    /// map with passages or decks it is the outdoor ground, not the floor level the body is on;
    /// [`Self::compat_layered_fixture`] rides the level. Test and fixture use only; a host sets its
    /// own.
    #[cfg(any(test, feature = "fixtures"))]
    #[must_use]
    pub fn compat_fixture() -> Self {
        Self {
            hull_fit_m: crate::compat::ground::HULL_FIT_M,
            step_bound_mm: crate::compat::ground::STEP_BOUND_MM,
            weld_m: crate::compat::surface::WELD_M,
            trim_m: crate::compat::surface::TRIM_M,
            trim_width_m: crate::compat::surface::TRIM_WIDTH_M,
            reach_m: crate::compat::surface::BODY_REACH_M,
            below_surface_m: crate::compat::state::UNDERGROUND_M,
            cell_m: 16.0,
            wall_pad_m: 8.0,
            support_step_m: crate::compat::state::PILOT_STEP_M,
            support_slack_m: 0.02,
            ground_rule: GroundRule::RawGrid,
        }
    }

    /// [`Self::compat_fixture`] with the layered moving floor: [`ColumnFloor::move_floor_y`] then
    /// answers [`crate::compat::hover_ground::sample_move_floor`] bit for bit, the floor level the
    /// body is on when passages are armed and the outdoor ground when there is no mesh. Test and
    /// fixture use only; a host sets its own.
    #[cfg(any(test, feature = "fixtures"))]
    #[must_use]
    pub fn compat_layered_fixture() -> Self {
        Self {
            ground_rule: GroundRule::Layered,
            ..Self::compat_fixture()
        }
    }

    /// The mesh over `triangles` with these sizes: the cell index at [`Self::cell_m`] and
    /// [`Self::wall_pad_m`], trim left out of the support floors by [`Self::trim_m`] and
    /// [`Self::trim_width_m`], and the support floors welded onto `terrain` within
    /// [`Self::weld_m`]. Unusable index sizes fall back as [`CellTriIndex::build`] does.
    #[must_use]
    pub fn build_mesh(
        &self,
        triangles: Vec<TunnelTriangle>,
        terrain: Option<&TerrainSampler>,
    ) -> TunnelCollisionMesh {
        TunnelCollisionMesh::new_tuned(
            triangles,
            self.cell_m,
            self.wall_pad_m,
            self.trim_m,
            self.trim_width_m,
        )
        .weld_with(terrain, self.weld_m)
    }
}

/// Extra support shapes a body on foot may stand on that are not part of the column (props,
/// crates, rubble): the top of the shape at an XZ.
pub trait SupportShapes {
    /// The id and top height (metres) of the support shape at `(x, z)`, or `None` where there is
    /// none. Of overlapping shapes the implementation answers the one a body should stand on.
    fn top_at(&self, x: f32, z: f32) -> Option<(u32, f32)>;
}

/// The [`SupportShapes`] of a terrain's skylight shafts: inside a shaft patch the drawn ground is
/// a prop a body on foot stands on (id `0`), not a floor of the column. Hulls ride the passage
/// floor under it.
#[derive(Clone, Copy, Debug)]
pub struct SkylightProps<'a>(pub &'a TerrainSampler);

impl SupportShapes for SkylightProps<'_> {
    fn top_at(&self, x: f32, z: f32) -> Option<(u32, f32)> {
        self.0.shaft_at(x, z).then(|| (0, self.0.height_at_world(x, z)))
    }
}

/// The two indices a [`ColumnFloor`] picks candidates with: one over the mesh's triangles (read
/// for lids) and one over its support floors.
#[derive(Clone, Copy)]
struct CandidateIndex<'a> {
    triangles: &'a dyn TriIndex,
    support: &'a dyn TriIndex,
}

/// The column ground query over a terrain and a mesh, as a [`FloorQuery`].
///
/// `mesh` is the mesh the query reads: pass `None` to read the terrain only (a world with its
/// mesh layers switched off). See the [module documentation](self) for the column rules.
///
/// [`FloorQuery`] methods:
///
/// - [`FloorQuery::floor_under`]: the floor of the span `y` is in.
/// - [`FloorQuery::raw_ground`]: the outdoor floor ([`FloorRule::RawGrid`]).
/// - [`FloorQuery::nearest_floor`]: the span floor nearest `y`; of equal distances the lowest.
/// - [`FloorQuery::rest_floor`]: the highest mesh span with at least `hull_clearance` under its
///   lid (or open), else the outdoor floor.
/// - [`FloorQuery::ceiling_over`]: the lid of the span `y` is in.
/// - [`FloorQuery::layer_of_point`]: the number of lids over the point.
///
/// A mesh floor's hit id is `Triangle(0)`: the column keeps heights, not triangle ids.
#[derive(Clone, Copy)]
pub struct ColumnFloor<'a> {
    terrain: Option<&'a TerrainSampler>,
    mesh: Option<&'a TunnelCollisionMesh>,
    params: ColumnFloorParams,
    index: Option<CandidateIndex<'a>>,
    support: Option<&'a dyn SupportShapes>,
    delta: Option<&'a dyn GroundDelta>,
}

impl fmt::Debug for ColumnFloor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ColumnFloor")
            .field("terrain", &self.terrain.is_some())
            .field("mesh_triangles", &self.mesh.map(|m| m.triangles.len()))
            .field("params", &self.params)
            .field("own_index", &self.index.is_some())
            .field("support_shapes", &self.support.is_some())
            .field("height_delta", &self.delta.is_some())
            .finish()
    }
}

impl<'a> ColumnFloor<'a> {
    /// The query over `terrain` and `mesh` with [`ColumnFloorParams::default`], the mesh's own
    /// cell index and no hooks.
    #[must_use]
    pub fn new(terrain: Option<&'a TerrainSampler>, mesh: Option<&'a TunnelCollisionMesh>) -> Self {
        Self {
            terrain,
            mesh,
            params: ColumnFloorParams::default(),
            index: None,
            support: None,
            delta: None,
        }
    }

    /// This query with `params`. The mesh's index, trim and weld are fixed when the mesh is built
    /// ([`ColumnFloorParams::build_mesh`]); the other sizes apply per query.
    #[must_use]
    pub fn with_params(mut self, params: ColumnFloorParams) -> Self {
        self.params = params;
        self
    }

    /// This query picking candidates through `triangles` (an index over the mesh's
    /// [`TunnelCollisionMesh::triangles`]) and `support` (an index over its
    /// [`TunnelCollisionMesh::support_floors`]) instead of the mesh's own cell index. Ids an
    /// index answers past its list are ignored.
    #[must_use]
    pub fn with_index(mut self, triangles: &'a dyn TriIndex, support: &'a dyn TriIndex) -> Self {
        self.index = Some(CandidateIndex { triangles, support });
        self
    }

    /// This query with extra support shapes for [`Self::floor_with_support`].
    #[must_use]
    pub fn with_support_shapes(mut self, shapes: &'a dyn SupportShapes) -> Self {
        self.support = Some(shapes);
        self
    }

    /// This query with a height added to the terrain floor of [`Self::move_floor_y`] (never to a
    /// mesh floor).
    #[must_use]
    pub fn with_height_delta(mut self, delta: &'a dyn GroundDelta) -> Self {
        self.delta = Some(delta);
        self
    }

    /// The sizes this query uses.
    #[must_use]
    pub fn params(&self) -> &ColumnFloorParams {
        &self.params
    }

    /// The column at `(x, z)`.
    #[must_use]
    pub fn column(&self, x: f32, z: f32) -> Column {
        self.column_over(self.terrain, x, z)
    }

    fn column_over(&self, terrain: Option<&TerrainSampler>, x: f32, z: f32) -> Column {
        let _span = tracing::trace_span!("column_floor.column").entered();
        match (self.mesh.filter(|m| !m.is_empty()), self.index) {
            (Some(mesh), Some(index)) => {
                let indexed = |near: &mut Vec<u32>, support: &mut Vec<u32>| {
                    indexed_column(mesh, index, terrain, x, z, near, support)
                };
                // The thread's reused id buffers; a nested query on this thread (an index that
                // queries a floor) or one during thread teardown takes fresh buffers instead.
                CANDIDATE_SCRATCH
                    .try_with(|cell| {
                        cell.try_borrow_mut().ok().map(|mut scratch| {
                            let scratch = &mut *scratch;
                            indexed(&mut scratch.near, &mut scratch.support)
                        })
                    })
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| indexed(&mut Vec::new(), &mut Vec::new()))
            }
            _ => column(terrain, self.mesh, x, z),
        }
    }

    /// The span of the column at `xz` that height `y` is in: its floor and the lid over it.
    #[must_use]
    pub fn support_at(&self, xz: [f32; 2], y: f32) -> GroundSupport {
        let col = self.column(xz[0], xz[1]);
        let span = col.span_at(y);
        let phys = span_to_phys(self.mesh.is_some(), &col, span, None);
        GroundSupport {
            floor: phys_to_compat_floor(xz[0], xz[1], phys),
            ceiling: span.ceiling,
        }
    }

    /// [`Self::support_at`] for a body whose origin is at `body_y`, asked
    /// [`ColumnFloorParams::reach_m`] over it.
    #[must_use]
    pub fn body_floor(&self, xz: [f32; 2], body_y: f32) -> GroundSupport {
        self.support_at(xz, body_y + self.params.reach_m)
    }

    /// The floor under a body whose origin is at `body_y`: [`Self::body_floor`]'s floor.
    #[must_use]
    pub fn move_floor(&self, xz: [f32; 2], body_y: f32) -> FloorSample {
        self.body_floor(xz, body_y).floor
    }

    /// The floor height a moving body whose origin is at `body_y` rides, by
    /// [`ColumnFloorParams::ground_rule`]: layered, the floor [`ColumnFloorParams::reach_m`] over
    /// the origin; raw grid (or with no mesh), the outdoor floor. The height delta hook is added
    /// on a terrain floor only.
    #[must_use]
    pub fn move_floor_y(&self, xz: [f32; 2], body_y: f32) -> f32 {
        let rule = if self.mesh.is_some() {
            self.params.ground_rule
        } else {
            GroundRule::RawGrid
        };
        let delta = || self.delta.map_or(0.0, |d| d.height_delta(xz[0], xz[1]));
        match self.floor_with_rule(xz, body_y + self.params.reach_m, rule) {
            Some(sample) => match sample.kind {
                FloorKind::Terrain | FloorKind::Recovered => sample.y + delta(),
                FloorKind::Surface | FloorKind::Support | FloorKind::Body => sample.y,
            },
            None => outdoor_sample(self.terrain, xz[0], xz[1]).point[1] + delta(),
        }
    }

    /// The floor a body with no height of its own yet is placed on at `xz`: the highest mesh span
    /// with at least [`ColumnFloorParams::hull_fit_m`] under its lid (or open), else the outdoor
    /// floor.
    #[must_use]
    pub fn place_floor(&self, xz: [f32; 2]) -> FloorSample {
        let outdoor = outdoor_sample(self.terrain, xz[0], xz[1]);
        if self.mesh.is_none() {
            return outdoor;
        }
        self.column(xz[0], xz[1])
            .highest_mesh_span(self.params.hull_fit_m)
            .map_or(outdoor, |span| span.floor)
    }

    /// The floor a body placed near height `hint_y` lands on: the floor of the span `hint_y` is
    /// in, except a mesh floor with less than [`ColumnFloorParams::hull_fit_m`] under its lid
    /// gives the outdoor floor. With no mesh (or an empty one), the outdoor floor.
    #[must_use]
    pub fn place_sample(&self, xz: [f32; 2], hint_y: f32) -> FloorSample {
        let [x, z] = xz;
        if self.mesh.is_none_or(TunnelCollisionMesh::is_empty) {
            return outdoor_sample(self.terrain, x, z);
        }
        let Some(sample) = self.floor_under(xz, hint_y) else {
            return outdoor_sample(self.terrain, x, z);
        };
        if sample.kind != FloorKind::Surface {
            return phys_to_compat_floor(x, z, sample);
        }
        let fits = match self.ceiling_over(xz, hint_y) {
            Some(lid) => lid - sample.y >= self.params.hull_fit_m,
            None => true,
        };
        if fits {
            phys_to_compat_floor(x, z, sample)
        } else {
            outdoor_sample(self.terrain, x, z)
        }
    }

    /// True when a body at `pos` is in a covered passage: a mesh span with a floor at most
    /// [`ColumnFloorParams::reach_m`] over `pos` and a lid over it. Reads the mesh only (the
    /// terrain does not enter the column). `false` with no mesh.
    #[must_use]
    pub fn underground(&self, pos: [f32; 3]) -> bool {
        if self.mesh.is_none() {
            return false;
        }
        let waist = pos[1] + self.params.reach_m;
        self.column_over(None, pos[0], pos[2]).spans().iter().any(|span| {
            span.floor.surface == FloorSurface::TunnelFloor
                && span.floor.point[1] <= waist
                && span.ceiling.is_some_and(|lid| lid > pos[1])
        })
    }

    /// True when a body whose feet are at `feet` is below the outdoor surface: in a covered span,
    /// or on an open mesh floor more than [`ColumnFloorParams::below_surface_m`] under the
    /// outdoor floor. `false` with no mesh.
    #[must_use]
    pub fn below_surface(&self, feet: [f32; 3]) -> bool {
        if self.mesh.is_none() {
            return false;
        }
        let span = self.body_floor([feet[0], feet[2]], feet[1]);
        if span.ceiling.is_some() {
            return true;
        }
        let ground = outdoor_sample(self.terrain, feet[0], feet[2]).point[1];
        span.floor.surface == FloorSurface::TunnelFloor && feet[1] < ground - self.params.below_surface_m
    }

    /// The floor of a body on foot with the support shapes applied: `floor` raised to the top of
    /// the shape at `xz` when that top is over `floor` and no more than
    /// [`ColumnFloorParams::support_step_m`] plus [`ColumnFloorParams::support_slack_m`] over
    /// `feet_y`. There is no step-down limit. `floor` unchanged without the hook.
    #[must_use]
    pub fn floor_with_support(&self, xz: [f32; 2], feet_y: f32, floor: f32) -> f32 {
        match self.support_top(xz, feet_y, floor) {
            Some((_, top)) => top,
            None => floor,
        }
    }

    /// [`Self::floor_with_support`] as a sample: the support shape's floor
    /// ([`FloorKind::Support`], [`FloorRule::SupportShape`], flat normal, layer of the point) when
    /// one carries the body, else `floor` unchanged.
    #[must_use]
    pub fn sample_with_support(&self, xz: [f32; 2], feet_y: f32, floor: PhysFloorSample) -> PhysFloorSample {
        match self.support_top(xz, feet_y, floor.y) {
            Some((id, top)) => PhysFloorSample {
                y: top,
                normal: [0.0, 1.0, 0.0],
                kind: FloorKind::Support,
                layer: self.layer_of_point([xz[0], top, xz[1]]),
                hit_id: FloorHitId::Support(id),
                rule: FloorRule::SupportShape,
            },
            None => floor,
        }
    }

    fn support_top(&self, xz: [f32; 2], feet_y: f32, floor: f32) -> Option<(u32, f32)> {
        let (id, top) = self.support?.top_at(xz[0], xz[1])?;
        (top <= feet_y + self.params.support_step_m + self.params.support_slack_m && top > floor)
            .then_some((id, top))
    }

    /// True when a floor change from `prev_mm` to `next_mm` between two ticks stays within
    /// [`ColumnFloorParams::step_bound_mm`].
    #[must_use]
    pub fn step_ok(&self, prev_mm: i32, next_mm: i32) -> bool {
        i64::from(next_mm.abs_diff(prev_mm)) <= i64::from(self.params.step_bound_mm)
    }
}

impl FloorQuery for ColumnFloor<'_> {
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<PhysFloorSample> {
        let col = self.column(xz[0], xz[1]);
        let span = col.span_at(y);
        Some(span_to_phys(self.mesh.is_some(), &col, span, None))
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
        Some(span_to_phys(
            self.mesh.is_some(),
            &col,
            best,
            Some(FloorRule::NearestBand),
        ))
    }

    fn rest_floor(&self, xz: [f32; 2], _y: f32, hull_clearance: f32) -> Option<PhysFloorSample> {
        let rule = if self.mesh.is_none() {
            FloorRule::TerrainOnly
        } else {
            let col = self.column(xz[0], xz[1]);
            if let Some(span) = col.highest_mesh_span(hull_clearance) {
                return Some(span_to_phys(true, &col, span, Some(FloorRule::HeadroomFit)));
            }
            FloorRule::TerrainInReach
        };
        self.raw_ground(xz).map(|mut s| {
            s.rule = rule;
            s
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat::ground::CompatFloorQuery;
    use crate::compat::mesh::synthetic_gallery;

    #[test]
    fn fixture_build_mesh_matches_the_compat_mesh() {
        let gallery = synthetic_gallery(6.0, 20.0, 1.0, 4.0, true);
        let params = ColumnFloorParams::compat_fixture();
        let tuned = params.build_mesh(gallery.triangles.clone(), None);
        let plain = TunnelCollisionMesh::new(gallery.triangles.clone()).welded(None);
        assert_eq!(tuned.support_floors().len(), plain.support_floors().len());
        for (a, b) in tuned.support_floors().iter().zip(plain.support_floors()) {
            for (va, vb) in [(a.a, b.a), (a.b, b.b), (a.c, b.c)] {
                assert_eq!(va.map(f32::to_bits), vb.map(f32::to_bits));
            }
        }
    }

    #[test]
    fn floor_under_matches_the_compat_query_on_a_gallery() {
        let mesh = synthetic_gallery(6.0, 20.0, 1.0, 4.0, false);
        let compat = CompatFloorQuery::new(None, Some(&mesh));
        let floor = ColumnFloor::new(None, Some(&mesh)).with_params(ColumnFloorParams::compat_fixture());
        for i in 0..40 {
            let x = -7.0 + i as f32 * 0.37;
            for y in [-2.0, 0.5, 1.0, 2.0, 4.5, 9.0] {
                assert_eq!(compat.floor_under([x, 3.0], y), floor.floor_under([x, 3.0], y));
                assert_eq!(compat.ceiling_over([x, 3.0], y), floor.ceiling_over([x, 3.0], y));
                assert_eq!(
                    compat.layer_of_point([x, y, 3.0]),
                    floor.layer_of_point([x, y, 3.0])
                );
            }
        }
    }

    #[test]
    fn step_bound_reads_the_params() {
        let floor = ColumnFloor::new(None, None);
        assert!(floor.step_ok(0, 40));
        assert!(!floor.step_ok(0, 41));
        let fixture = floor.with_params(ColumnFloorParams::compat_fixture());
        assert!(fixture.step_ok(0, 50));
        assert!(!fixture.step_ok(0, 300));
    }

    #[test]
    fn a_step_between_the_ends_of_the_range_is_not_ok() {
        let floor = ColumnFloor::new(None, None);
        for (a, b) in [(i32::MIN, i32::MAX), (i32::MAX, i32::MIN), (0, i32::MIN)] {
            assert!(!floor.step_ok(a, b));
        }
        assert!(floor.step_ok(i32::MIN, i32::MIN + 40));
        let none = floor.with_params(ColumnFloorParams {
            step_bound_mm: -1,
            ..ColumnFloorParams::compat_fixture()
        });
        assert!(!none.step_ok(5, 5));
    }
}
