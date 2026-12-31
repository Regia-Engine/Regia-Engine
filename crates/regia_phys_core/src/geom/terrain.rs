// SPDX-License-Identifier: MPL-2.0
//! Terrain surfaces a lockstep sim reads heights and slopes from (spec 142 § 4.2).
//!
//! [`TerrainHeight`] is the one query surface: a sampled grid ([`super::height::HeightGrid`]), an analytic
//! displacement on its own ([`crate::field::DisplacementField`]), the two together
//! ([`super::height::DisplacedGrid`]) and any other ground a crate owns (a cooked triangle lattice, say) answer
//! the same five questions, so movement and ray code is written once against the trait.
//!
//! Every implementation in this crate is Strict: `+ - * /`, comparisons, the exact rounding functions
//! (`floor`, `trunc`, `round`, `ceil`) and the portable `det_*` min/max/clamp only, so its bits are the same
//! on every target.

use crate::float::{det_max, det_min};
use crate::geom::height::{HeightGrid, HeightHookResolver, NoHeightHooks, normal as height_normal};
use crate::geom::poly2::{polygon_contains, segment_distance};
use crate::geom::tri_source::{
    HeightSurface, SourceTriangle, TriangleSource, height_bounds, height_is_convex_vertex,
    height_is_in_vertex_cone, height_neighbor_normal, height_triangle_by_id, height_triangle_vertices_by_id,
    height_visit_overlap_ids, height_visit_overlaps,
};
use crate::geom::tris::{GroundHit, LayeredGroundParams, StaticTriSet};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, Vec3};
use crate::state::{self, DetReadLimits, DetReader, DetState, DetStateError, DetWriter, SnapshotKind};

/// Current [`DetState`] snapshot layout version for [`LayeredTerrain`] (ADR-15910).
pub const LAYERED_TERRAIN_SNAPSHOT_VERSION: u32 = 3;

/// Oldest [`LayeredTerrain`] snapshot version accepted by [`LayeredTerrain::restore_with_hooks`]
/// and [`upgrade_layered_terrain_snapshot`].
pub const MIN_LAYERED_TERRAIN_SNAPSHOT_VERSION: u32 = 2;

/// A ground surface: height, slope and a conservative "is this ray segment above every sample" test.
///
/// Heights are metres along `+y`; `(x, z)` is the world's level plane. A method returns `None` where the
/// surface has no ground at all (off its map, or a hole cut in it); a grid clamps to its edge instead and
/// always answers.
pub trait TerrainHeight {
    /// The ground height at `(x, z)`, displacement included.
    fn height(&self, x: f32, z: f32) -> Option<f32>;

    /// The ground height at `(x, z)` without any displacement: the surface as authored.
    fn base_height(&self, x: f32, z: f32) -> Option<f32>;

    /// The slope `(dh/dx, dh/dz)` at `(x, z)`, displacement included.
    fn gradient(&self, x: f32, z: f32) -> Option<[f32; 2]>;

    /// Smooth footprint slope `(dh/dx, dh/dz)` at `(x, z)` used for body tilt on open ground.
    ///
    /// Defaults to [`TerrainHeight::gradient`]; sampled height grids override this with their
    /// continuous cubic B-spline slope.
    fn footprint_gradient(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        self.gradient(x, z)
    }

    /// Whether every point of the segment from `p0 + d * i / steps` to `p0 + d * j / steps` is at or above
    /// every sample the surface could put under it, so a ray march may skip the steps between. `false`
    /// whenever that cannot be shown cheaply (the default), which only costs the march its skip.
    fn above_run(&self, _p0: [f32; 3], _d: [f32; 3], _i: usize, _j: usize, _steps: usize) -> bool {
        false
    }

    /// Whether the surface moves with time (a displacement is active), so a height read on one tick may
    /// differ on the next and must not be cached across ticks.
    fn displaced(&self) -> bool {
        false
    }
}

/// Tie-breaking rule when a height-grid sample and an extra floor layer sit at the exact same
/// height `y` (within `tie_epsilon`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FloorTieOrder {
    /// Prefer the extra floor layer triangle over the base height grid on exact ties.
    #[default]
    LayerFirst,
    /// Prefer the base height grid over an extra floor layer triangle on exact ties.
    TerrainFirst,
}

/// Which hole masks suppress the base height grid in a [`LayeredTerrain`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HoleMaskMode {
    /// Suppress the base height grid when either its cell mask or the extra layer set's even-odd
    /// hole polygons mark `(x, z)` as a hole.
    #[default]
    CellAndPolygon,
    /// Consult only the height grid's cell mask.
    CellOnly,
    /// Consult only the extra layer set's even-odd hole polygons.
    PolygonOnly,
}

/// Caller-supplied escape-hatch hook for [`LayeredTerrain`] floor selection.
///
/// Receives `(x, z, ref_y, candidates)` sorted in canonical descending-height order and returns
/// the selected [`GroundHit`]. Must follow Strict arithmetic rules.
#[derive(Clone, Copy)]
pub struct FloorSelectFn(pub fn(f32, f32, f32, &[GroundHit]) -> Option<GroundHit>);

impl PartialEq for FloorSelectFn {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl Eq for FloorSelectFn {}

impl core::hash::Hash for FloorSelectFn {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        (self.0 as *const ()).hash(state);
    }
}

impl core::fmt::Debug for FloorSelectFn {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("FloorSelectFn")
            .field(&(self.0 as *const ()))
            .finish()
    }
}

/// Parameterized rules controlling how [`LayeredTerrain`] resolves holes and extra floor layers.
///
/// Operation order of [`LayeredTerrain::standing_floor`]:
/// 1. Collect the base height-grid hit (unless suppressed by `hole_mode` or outside `EdgeRule`)
///    and every walkable floor hit from `layers` at `(x, z)`.
/// 2. Sort candidates by descending `height` (`b.height.total_cmp(&a.height)`), breaking exact
///    ties by `tie_order`.
/// 3. If `custom_select` is `Some(f)`, return `(f.0)(x, z, ref_y, &candidates)`.
/// 4. Otherwise compute `cap = ref_y + step_up` (`f32` add) and return the first candidate with
///    `candidate.height <= cap`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayeredTerrainRule {
    /// Maximum vertical step-up above `ref_y` accepted by [`LayeredTerrain::standing_floor`],
    /// metres. Neutral default: `0.5` m (from [`LayeredGroundParams::REGIA`]).
    pub step_up: f32,
    /// How exact height ties between the height grid and an extra floor layer are broken.
    pub tie_order: FloorTieOrder,
    /// Which hole masks suppress the base height grid.
    pub hole_mode: HoleMaskMode,
    /// Optional escape-hatch selector over the sorted candidate floor list.
    pub custom_select: Option<FloorSelectFn>,
}

impl Default for LayeredTerrainRule {
    fn default() -> Self {
        Self {
            step_up: LayeredGroundParams::REGIA.step_up,
            tie_order: FloorTieOrder::LayerFirst,
            hole_mode: HoleMaskMode::CellAndPolygon,
            custom_select: None,
        }
    }
}

/// A base [`HeightGrid`] combined with extra floor layers, overhangs, bridges, walls, ceilings and
/// holes in a [`StaticTriSet`].
///
/// Both [`TerrainHeight`] and [`TriangleSource`] are implemented over the combined geometry.
/// In [`TriangleSource`], triangle ids `[0, grid_triangle_count)` address the height grid in
/// ascending `(row * (cols - 1) + col) * 2 + tri_in_cell` order, and ids
/// `[grid_triangle_count, grid_triangle_count + layers.triangle_count())` address `layers` in
/// ascending triangle id order.
#[derive(Clone, Debug)]
pub struct LayeredTerrain {
    grid: HeightGrid,
    layers: StaticTriSet,
    rule: LayeredTerrainRule,
}

impl LayeredTerrain {
    /// Combine `grid` with extra floor/wall/ceiling `layers` using default [`LayeredTerrainRule`].
    #[must_use]
    pub fn new(grid: HeightGrid, layers: StaticTriSet) -> Self {
        Self {
            grid,
            layers,
            rule: LayeredTerrainRule::default(),
        }
    }

    /// Wrap a [`HeightGrid`] with no extra floor layers.
    #[must_use]
    pub fn from_grid(grid: HeightGrid) -> Self {
        Self::new(grid, StaticTriSet::empty())
    }

    /// Replace the floor-resolution rule.
    #[must_use]
    pub fn with_rule(mut self, rule: LayeredTerrainRule) -> Self {
        self.rule = rule;
        self
    }

    /// The base height grid.
    #[must_use]
    pub fn grid(&self) -> &HeightGrid {
        &self.grid
    }

    /// Mutable access to the base height grid.
    pub fn grid_mut(&mut self) -> &mut HeightGrid {
        &mut self.grid
    }

    /// The extra floor/wall/ceiling triangle layers and even-odd holes.
    #[must_use]
    pub fn layers(&self) -> &StaticTriSet {
        &self.layers
    }

    /// The active floor-resolution rule.
    #[must_use]
    pub fn rule(&self) -> LayeredTerrainRule {
        self.rule
    }

    /// Number of triangle id slots reserved for the base height grid (`2 * (cols - 1) * (rows - 1)`).
    #[inline]
    #[must_use]
    pub fn grid_triangle_count(&self) -> u32 {
        (2 * (self.grid.cols() - 1) * (self.grid.rows() - 1)) as u32
    }

    /// Whether the base height grid is suppressed by a hole at `(x, z)` under `rule.hole_mode`.
    /// Polygon cuts remove each closed grid cell touched by their interior or boundary, including
    /// both cell triangles. Subcell cuts are conservatively widened to whole cells.
    #[must_use]
    pub fn in_hole(&self, x: f32, z: f32) -> bool {
        self.grid
            .world_cell_at(x, z)
            .is_some_and(|(ix, iz)| self.cell_suppressed(ix, iz))
    }

    fn surface(&self) -> HeightSurface<'_> {
        HeightSurface {
            grid: &self.grid,
            disp: None,
            cell_materials: &[],
            hole_policy: Some(self),
        }
    }

    // A polygon touching a closed cell removes the entire cell, including both triangles.
    pub(crate) fn cell_suppressed(&self, ix: usize, iz: usize) -> bool {
        if self.rule.hole_mode != HoleMaskMode::PolygonOnly && self.grid.is_cell_hole(ix, iz) {
            return true;
        }
        if self.rule.hole_mode == HoleMaskMode::CellOnly {
            return false;
        }
        let f = self.grid.frame();
        let x0 = f.origin[0] + ix as f32 * f.spacing;
        let z0 = f.origin[1] + iz as f32 * f.spacing;
        let x1 = f.origin[0] + (ix + 1) as f32 * f.spacing;
        let z1 = f.origin[1] + (iz + 1) as f32 * f.spacing;
        let corners = [(x0, z0), (x1, z0), (x1, z1), (x0, z1)];
        self.layers.holes().any(|poly| {
            corners.iter().any(|&(x, z)| polygon_contains(poly, x, z))
                || poly
                    .iter()
                    .any(|&[x, z]| x >= x0 && x <= x1 && z >= z0 && z <= z1)
                || poly.iter().zip(poly.iter().cycle().skip(1)).any(|(&a, &b)| {
                    corners
                        .iter()
                        .zip(corners.iter().cycle().skip(1))
                        .any(|(&c, &d)| segment_distance((a[0], a[1]), (b[0], b[1]), c, d) == 0.0)
                })
        })
    }

    /// All walkable floors at `(x, z)` across the base height grid (when not suppressed by a hole
    /// or `EdgeRule`) and `layers`, sorted by descending height with ties broken by
    /// `rule.tie_order`.
    #[must_use]
    pub fn floors_at(&self, x: f32, z: f32) -> Vec<GroundHit> {
        let _span = tracing::trace_span!("layered_terrain_floors").entered();
        let mut out = Vec::new();
        if self.grid.world_cell_at(x, z).is_some() && !self.in_hole(x, z) {
            let h = self.grid.base_height(x, z);
            let grad = self.grid.gradient_with(x, z, None);
            out.push(GroundHit {
                height: h,
                normal: height_normal(grad),
                terrain: true,
            });
        }
        let mut layer_floors = Vec::new();
        self.layers.floor_hits_at(x, z, &mut layer_floors);
        for (y, n, _id) in layer_floors {
            out.push(GroundHit {
                height: y,
                normal: n,
                terrain: false,
            });
        }
        let tie_order = self.rule.tie_order;
        out.sort_by(|a, b| {
            b.height.total_cmp(&a.height).then_with(|| match tie_order {
                FloorTieOrder::LayerFirst => a.terrain.cmp(&b.terrain),
                FloorTieOrder::TerrainFirst => b.terrain.cmp(&a.terrain),
            })
        });
        out
    }

    /// Standing floor at `(x, z)` for a body at height `ref_y` (module docs for exact order).
    #[must_use]
    pub fn standing_floor(&self, x: f32, z: f32, ref_y: f32) -> Option<GroundHit> {
        let candidates = self.floors_at(x, z);
        if let Some(custom) = self.rule.custom_select {
            return (custom.0)(x, z, ref_y, &candidates);
        }
        let cap = ref_y + self.rule.step_up;
        candidates.into_iter().find(|hit| hit.height <= cap)
    }

    /// Highest floor at `(x, z)` at or below `max_y`.
    #[must_use]
    pub fn highest_floor(&self, x: f32, z: f32, max_y: f32) -> Option<GroundHit> {
        self.floors_at(x, z).into_iter().find(|hit| hit.height <= max_y)
    }

    /// Lowest overhead ceiling or upper floor above `ref_y` at `(x, z)` from `layers` within
    /// `layers.params().overhead_reach`.
    #[must_use]
    pub fn overhead(&self, x: f32, z: f32, ref_y: f32) -> Option<f32> {
        self.layers
            .overhead(x, z, ref_y, self.layers.params().overhead_reach)
    }
}

impl TerrainHeight for LayeredTerrain {
    fn height(&self, x: f32, z: f32) -> Option<f32> {
        self.floors_at(x, z).first().map(|h| h.height)
    }

    fn base_height(&self, x: f32, z: f32) -> Option<f32> {
        self.floors_at(x, z).first().map(|h| h.height)
    }

    fn gradient(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        let top = self.floors_at(x, z).into_iter().next()?;
        if top.terrain {
            return Some(self.grid.gradient_with(x, z, None));
        }
        if top.normal[1].is_nan() || top.normal[1].abs() <= 1e-6 {
            return None;
        }
        Some([-top.normal[0] / top.normal[1], -top.normal[2] / top.normal[1]])
    }

    fn above_run(&self, p0: [f32; 3], d: [f32; 3], i: usize, j: usize, steps: usize) -> bool {
        self.layers.is_empty() && self.grid.above_run(p0, d, i, j, steps)
    }
}

impl TriangleSource for LayeredTerrain {
    fn visit_overlaps(&self, aabb: Aabb, visit: &mut dyn FnMut(SourceTriangle) -> bool) {
        let mut keep_going = true;
        let _span = tracing::trace_span!("layered_terrain_triangles").entered();
        height_visit_overlaps(self.surface(), aabb, &mut |tri| {
            if !visit(tri) {
                keep_going = false;
                false
            } else {
                true
            }
        });
        if !keep_going {
            return;
        }
        let base_id = self.grid_triangle_count();
        self.layers.visit_overlaps(aabb, &mut |mut tri| {
            tri.id = base_id.saturating_add(tri.id);
            visit(tri)
        });
    }

    fn visit_overlap_ids(&self, aabb: Aabb, visit: &mut dyn FnMut(u32) -> bool) {
        let mut keep_going = true;
        let _span = tracing::trace_span!("layered_terrain_triangles").entered();
        height_visit_overlap_ids(self.surface(), aabb, &mut |id| {
            if !visit(id) {
                keep_going = false;
                false
            } else {
                true
            }
        });
        if !keep_going {
            return;
        }
        let base_id = self.grid_triangle_count();
        self.layers
            .visit_overlap_ids(aabb, &mut |id| visit(base_id.saturating_add(id)));
    }

    fn triangle_by_id(&self, id: u32) -> Option<SourceTriangle> {
        let _span = tracing::trace_span!("layered_terrain_triangle").entered();
        let base_id = self.grid_triangle_count();
        if id < base_id {
            height_triangle_by_id(self.surface(), id)
        } else {
            let mut tri = self.layers.triangle_by_id(id - base_id)?;
            tri.id = id;
            Some(tri)
        }
    }

    fn triangle_vertices_by_id(&self, id: u32) -> Option<[Vec3; 3]> {
        let _span = tracing::trace_span!("layered_terrain_triangle").entered();
        let base_id = self.grid_triangle_count();
        if id < base_id {
            height_triangle_vertices_by_id(self.surface(), id)
        } else {
            self.layers.triangle_vertices_by_id(id - base_id)
        }
    }

    fn bounds(&self) -> Aabb {
        let _span = tracing::trace_span!("layered_terrain_bounds").entered();
        let g = height_bounds(self.surface());
        if self.layers.is_empty() {
            return g;
        }
        let l = self.layers.bounds();
        Aabb {
            lower: Vec3::new(
                det_min(g.lower.x, l.lower.x),
                det_min(g.lower.y, l.lower.y),
                det_min(g.lower.z, l.lower.z),
            ),
            upper: Vec3::new(
                det_max(g.upper.x, l.upper.x),
                det_max(g.upper.y, l.upper.y),
                det_max(g.upper.z, l.upper.z),
            ),
        }
    }

    fn neighbor_normal(&self, id: u32, edge_index: usize) -> Option<Vec3> {
        let base_id = self.grid_triangle_count();
        if id < base_id {
            height_neighbor_normal(self.surface(), id, edge_index)
        } else {
            None
        }
    }

    fn is_convex_vertex(&self, id: u32, vertex_index: usize) -> bool {
        let base_id = self.grid_triangle_count();
        if id < base_id {
            height_is_convex_vertex(self.surface(), id, vertex_index)
        } else {
            true
        }
    }

    fn is_in_vertex_cone(&self, id: u32, vertex_index: usize, local_normal: Vec3, tolerance: f32) -> bool {
        let base_id = self.grid_triangle_count();
        if id < base_id {
            height_is_in_vertex_cone(self.surface(), id, vertex_index, local_normal, tolerance)
        } else {
            true
        }
    }
}

impl StateHash for LayeredTerrain {
    fn hash_into(&self, mix: &mut Mix) {
        self.grid.hash_into(mix);
        self.layers.hash_into(mix);
        mix.f32(self.rule.step_up);
        mix.u64(match self.rule.tie_order {
            FloorTieOrder::LayerFirst => 0,
            FloorTieOrder::TerrainFirst => 1,
        });
        mix.u64(match self.rule.hole_mode {
            HoleMaskMode::CellAndPolygon => 0,
            HoleMaskMode::CellOnly => 1,
            HoleMaskMode::PolygonOnly => 2,
        });
        mix.u64(u64::from(self.rule.custom_select.is_some()));
    }
}

impl LayeredTerrain {
    /// Decode a v3 [`LayeredTerrain`] body, resolving any custom [`HeightGrid`] hook through
    /// `resolver` (ADR-15910).
    pub fn load_with_hooks<R: HeightHookResolver + ?Sized>(
        r: &mut DetReader<'_>,
        resolver: &R,
    ) -> Result<Self, DetStateError> {
        let grid = HeightGrid::load_with_hooks(r, resolver)?;
        Self::load_tail(r, grid)
    }

    fn load_v2(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let grid = HeightGrid::load_v2(r)?;
        Self::load_tail(r, grid)
    }

    fn load_tail(r: &mut DetReader<'_>, grid: HeightGrid) -> Result<Self, DetStateError> {
        let layers = StaticTriSet::load(r)?;
        let step_up = r.f32()?;
        let tie_order = match r.u8()? {
            0 => FloorTieOrder::LayerFirst,
            1 => FloorTieOrder::TerrainFirst,
            v => return Err(DetStateError::bad_value(format_args!("floor tie order {v}"))),
        };
        let hole_mode = match r.u8()? {
            0 => HoleMaskMode::CellAndPolygon,
            1 => HoleMaskMode::CellOnly,
            2 => HoleMaskMode::PolygonOnly,
            v => return Err(DetStateError::bad_value(format_args!("hole mask mode {v}"))),
        };
        if r.bool()? {
            return Err(DetStateError::bad_value(
                "custom floor selector cannot be restored from snapshot",
            ));
        }
        Ok(Self {
            grid,
            layers,
            rule: LayeredTerrainRule {
                step_up,
                tie_order,
                hole_mode,
                custom_select: None,
            },
        })
    }

    /// Restore a framed [`LayeredTerrain`] snapshot under [`DetReadLimits::DEFAULT`], resolving any
    /// v3 custom [`HeightGrid`] hooks through `resolver` (ADR-15910).
    pub fn restore_with_hooks<R: HeightHookResolver + ?Sized>(
        bytes: &[u8],
        resolver: &R,
    ) -> Result<(u64, Self), DetStateError> {
        Self::restore_with_hooks_with_limits(bytes, DetReadLimits::DEFAULT, resolver)
    }

    /// [`LayeredTerrain::restore_with_hooks`] with explicit [`DetReadLimits`].
    pub fn restore_with_hooks_with_limits<R: HeightHookResolver + ?Sized>(
        bytes: &[u8],
        limits: DetReadLimits,
        resolver: &R,
    ) -> Result<(u64, Self), DetStateError> {
        let _span = tracing::trace_span!("layered_terrain.restore_with_hooks", len = bytes.len()).entered();
        let (tick, version, mut body) = state::open_frame_upto(
            bytes,
            limits,
            SnapshotKind::State,
            <Self as DetState>::STATE_TAG,
            LAYERED_TERRAIN_SNAPSHOT_VERSION,
        )?;
        let terrain = if version == LAYERED_TERRAIN_SNAPSHOT_VERSION {
            Self::load_with_hooks(&mut body, resolver)?
        } else if version >= MIN_LAYERED_TERRAIN_SNAPSHOT_VERSION {
            Self::load_v2(&mut body)?
        } else {
            return Err(DetStateError::BadVersion {
                found: version,
                expected: LAYERED_TERRAIN_SNAPSHOT_VERSION,
            });
        };
        body.finish()?;
        Ok((tick, terrain))
    }
}

/// Migrate a framed [`LayeredTerrain`] snapshot to [`LAYERED_TERRAIN_SNAPSHOT_VERSION`] at the
/// same tick (ADR-15910).
pub fn upgrade_layered_terrain_snapshot(bytes: &[u8]) -> Result<Vec<u8>, DetStateError> {
    upgrade_layered_terrain_snapshot_with_limits(bytes, DetReadLimits::DEFAULT)
}

/// [`upgrade_layered_terrain_snapshot`] with explicit [`DetReadLimits`].
pub fn upgrade_layered_terrain_snapshot_with_limits(
    bytes: &[u8],
    limits: DetReadLimits,
) -> Result<Vec<u8>, DetStateError> {
    let _span = tracing::trace_span!("layered_terrain.upgrade_snapshot", len = bytes.len()).entered();
    let (tick, version, mut body) = state::open_frame_upto(
        bytes,
        limits,
        SnapshotKind::State,
        <LayeredTerrain as DetState>::STATE_TAG,
        LAYERED_TERRAIN_SNAPSHOT_VERSION,
    )?;
    if version == LAYERED_TERRAIN_SNAPSHOT_VERSION {
        return Ok(bytes.to_vec());
    }
    if version < MIN_LAYERED_TERRAIN_SNAPSHOT_VERSION {
        return Err(DetStateError::BadVersion {
            found: version,
            expected: LAYERED_TERRAIN_SNAPSHOT_VERSION,
        });
    }
    let terrain = LayeredTerrain::load_v2(&mut body)?;
    body.finish()?;
    state::snapshot(&terrain, tick)
}

impl DetState for LayeredTerrain {
    const STATE_TAG: [u8; 8] = *b"lyrter01";
    const STATE_VERSION: u32 = LAYERED_TERRAIN_SNAPSHOT_VERSION;

    fn save(&self, w: &mut DetWriter) {
        self.grid.save(w);
        self.layers.save(w);
        w.f32(self.rule.step_up);
        w.u8(match self.rule.tie_order {
            FloorTieOrder::LayerFirst => 0,
            FloorTieOrder::TerrainFirst => 1,
        });
        w.u8(match self.rule.hole_mode {
            HoleMaskMode::CellAndPolygon => 0,
            HoleMaskMode::CellOnly => 1,
            HoleMaskMode::PolygonOnly => 2,
        });
        w.bool(self.rule.custom_select.is_some());
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Self::load_with_hooks(r, &NoHeightHooks)
    }
}
