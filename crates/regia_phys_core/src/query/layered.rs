// SPDX-License-Identifier: MPL-2.0
//! Layered ground queries combining a heightfield, displacement and static triangles (spec 142 § 5).
//!
//! [`LayeredGround`] answers multi-level floor selection (step-up reach, static surface winning
//! equal-height ties, active displacement carry, lost-depth recovery and free fall), post-motion
//! terrain carry, kink-aware ride and tilt gradients, solid ray entry with peak skipping and
//! terrain-hole handling, and camera floor/ceiling view spans.
//!
//! Static triangles are queried directly through [`StaticTriSet`]'s CSR grid by default, or
//! through any [`TriIndex`] supplied via [`LayeredGround::with_index`] (order-independent via
//! smallest-triangle-id tie-breaking). Every query takes `&self`, mutates no saved state and gives
//! identical results at any worker count.
//!
//! Lengths and thresholds are [`LayeredGroundParams`] and [`ViewSpanParams`] fields. The decisions
//! whose shape differs between games (the free-fall decision, the rules for a static set without
//! triangles or holes, which roofs count as layers) are [`LayeredPolicy`], set with
//! [`LayeredGround::with_policy`]. The "Exact operation order" section of [`LayeredGround`] writes
//! every formula down, so a game can compute its parameters in closed form from its own numbers.

use crate::det_math::Mode;
use crate::float::{det_cmp, det_min};
use crate::geom::TerrainHeight;
use crate::geom::height::normal as slope_normal;
use crate::geom::poly2::ride_axis;
use crate::geom::tri_index::TriIndex;
use crate::geom::tris::{GroundHit, LayeredGroundParams, StaticTriSet};
use crate::hash::{Mix, StateHash};
use crate::query::floor::{
    FloorBodyPolicy, FloorHitId, FloorHolePolicy, FloorKind, FloorLayerMode, FloorQuery, FloorRule,
    FloorSample, FloorTiePolicy, FloorUnderRule, SurfaceTag,
};
use crate::query::terrain_ray::{RayMarchParams, march_step_bisect, normalize_ray_segment, terrain_entry};
use crate::query::unified::{BodyFloorProbe, BodyQueryBackend, BodyTypeMask, probe_body_floors};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Standard 64-bit FNV-1a offset basis.
const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// Standard 64-bit FNV-1a prime.
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn add3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

#[inline]
fn scale3(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

#[inline]
fn fnv1a_extend(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

/// Combine a terrain fingerprint and an optional static-surface fingerprint into one 64-bit
/// ground fingerprint (FNV-1a).
#[must_use]
pub fn combine_fingerprints(terrain_fp: u64, surfaces_fp: Option<u64>) -> u64 {
    let mut h = fnv1a_extend(FNV1A_OFFSET, &terrain_fp.to_le_bytes());
    match surfaces_fp {
        None => h = fnv1a_extend(h, &[0u8]),
        Some(sfp) => {
            h = fnv1a_extend(h, &[1u8]);
            h = fnv1a_extend(h, &sfp.to_le_bytes());
        }
    }
    h
}

/// Parameters controlling camera floor/ceiling span selection in [`LayeredGround::view_span_with`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewSpanParams {
    /// Minimum vertical gap above the chosen floor before a roof counts as a ceiling, meters.
    pub min_ceiling_gap: f32,
    /// Depth below a terrain floor at which the query checks for a cave floor underneath, meters.
    pub under_terrain_margin: f32,
    /// Offset below the terrain height where the cave-floor search begins, meters.
    pub lower_search_drop: f32,
    /// Minimum drop from the terrain roof to a standing floor underneath for the terrain to act
    /// as a cave roof rather than the floor, meters.
    pub min_cave_drop: f32,
}

impl ViewSpanParams {
    /// Neutral engine defaults.
    pub const REGIA: ViewSpanParams = ViewSpanParams {
        min_ceiling_gap: 0.5,
        under_terrain_margin: 0.25,
        lower_search_drop: 1.0,
        min_cave_drop: 2.5,
    };
}

impl Default for ViewSpanParams {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for ViewSpanParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.min_ceiling_gap.hash_into(mix);
        self.under_terrain_margin.hash_into(mix);
        self.lower_search_drop.hash_into(mix);
        self.min_cave_drop.hash_into(mix);
    }
}

impl DetState for ViewSpanParams {
    const STATE_TAG: [u8; 8] = *b"vwspanp\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.min_ceiling_gap);
        w.f32(self.under_terrain_margin);
        w.f32(self.lower_search_drop);
        w.f32(self.min_cave_drop);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            min_ceiling_gap: r.f32()?,
            under_terrain_margin: r.f32()?,
            lower_search_drop: r.f32()?,
            min_cave_drop: r.f32()?,
        })
    }
}

/// Rule deciding whether the floor selected for a query point is free fall.
///
/// `y` is the height of the queried point and `height` the height of the floor selected for it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FreeFallDecision {
    /// The floor selection's own result decides: free fall exactly when no floor was selected.
    /// Regia default.
    Selection,
    /// Height sentinel with the inclusive edge: free fall when `height <= y - threshold` (one
    /// `f32` subtraction, then the comparison).
    AtOrBelow {
        /// Distance below the query point at which a selected floor stops counting, meters.
        threshold: f32,
    },
    /// Height sentinel with the strict edge: free fall when `height < y - threshold` (one `f32`
    /// subtraction, then the comparison).
    StrictlyBelow {
        /// Distance below the query point beyond which a selected floor stops counting, meters.
        threshold: f32,
    },
}

impl FreeFallDecision {
    /// Whether the selected floor is free fall. `selected_free_fall` is the selection's own result
    /// and `height` the floor height it selected for the point at height `y`.
    #[must_use]
    pub fn is_free_fall(self, selected_free_fall: bool, height: f32, y: f32) -> bool {
        match self {
            Self::Selection => selected_free_fall,
            Self::AtOrBelow { threshold } => height <= y - threshold,
            Self::StrictlyBelow { threshold } => height < y - threshold,
        }
    }
}

impl StateHash for FreeFallDecision {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::Selection => mix.u64(0),
            Self::AtOrBelow { threshold } => {
                mix.u64(1);
                threshold.hash_into(mix);
            }
            Self::StrictlyBelow { threshold } => {
                mix.u64(2);
                threshold.hash_into(mix);
            }
        }
    }
}

impl DetState for FreeFallDecision {
    const STATE_TAG: [u8; 8] = *b"ffdec\0\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match *self {
            Self::Selection => w.u8(0),
            Self::AtOrBelow { threshold } => {
                w.u8(1);
                w.f32(threshold);
            }
            Self::StrictlyBelow { threshold } => {
                w.u8(2);
                w.f32(threshold);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::Selection),
            1 => Ok(Self::AtOrBelow { threshold: r.f32()? }),
            2 => Ok(Self::StrictlyBelow { threshold: r.f32()? }),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FreeFallDecision tag {v}"),
            }),
        }
    }
}

/// Free-fall encoding of the layered queries' float answers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FreeFallParams {
    /// Height the float-returning queries report in free fall, as a drop below the queried point:
    /// `y - drop` (one `f32` subtraction). Regia default `1000.0` meters.
    pub drop: f32,
    /// Rule deciding whether a selected floor is free fall for [`LayeredGround::ground_below`] and
    /// for [`LayeredGround::floor_after_motion`] and [`LayeredGround::floor_and_tilt_after_motion`].
    pub decision: FreeFallDecision,
}

impl FreeFallParams {
    /// Regia defaults: the selection's own result decides, drop `1000.0` meters.
    pub const REGIA: FreeFallParams = FreeFallParams {
        drop: 1000.0,
        decision: FreeFallDecision::Selection,
    };

    /// Height-sentinel encoding: drop `1000.0` meters, and a floor at or below `y - 999.0` is free
    /// fall.
    pub const HEIGHT_SENTINEL: FreeFallParams = FreeFallParams {
        drop: 1000.0,
        decision: FreeFallDecision::AtOrBelow { threshold: 999.0 },
    };
}

impl Default for FreeFallParams {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for FreeFallParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.drop.hash_into(mix);
        self.decision.hash_into(mix);
    }
}

impl DetState for FreeFallParams {
    const STATE_TAG: [u8; 8] = *b"ffprm\0\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.drop);
        self.decision.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let drop = r.f32()?;
        let decision = FreeFallDecision::load(r)?;
        Ok(Self { drop, decision })
    }
}

/// Which rules apply to an attached static set that has no triangles and no holes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EmptySetRule {
    /// The heightfield answers directly, exactly as when no set is attached (Regia default): the
    /// terrain height is the floor whatever the point's height, a point under the surface is not
    /// free fall, a solid ray starting under the surface enters it at once, and the layer is `0`.
    #[default]
    TerrainOnly,
    /// The layered rules apply, exactly as for a set with triangles: step-up reach, lost-depth
    /// recovery, the under-terrain skip of the solid ray and the terrain roof in the layer count.
    Layered,
}

impl StateHash for EmptySetRule {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match self {
            Self::TerrainOnly => 0,
            Self::Layered => 1,
        });
    }
}

impl DetState for EmptySetRule {
    const STATE_TAG: [u8; 8] = *b"empset\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(match self {
            Self::TerrainOnly => 0,
            Self::Layered => 1,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::TerrainOnly),
            1 => Ok(Self::Layered),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid EmptySetRule tag {v}"),
            }),
        }
    }
}

/// Which roofs above a point are counted as layers by [`FloorQuery::layer_of_point`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RoofCountRule {
    /// Every roof triangle over the point within the overhead reach counts, floors and ceilings
    /// alike, each level found through the index (Regia default).
    #[default]
    AllRoofs,
    /// Every floor triangle within the reach counts, and the other roofs contribute only their
    /// lowest level, unless it lies within `head_clearance` of a counted floor.
    NearestRoofOnly,
}

impl StateHash for RoofCountRule {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match self {
            Self::AllRoofs => 0,
            Self::NearestRoofOnly => 1,
        });
    }
}

impl DetState for RoofCountRule {
    const STATE_TAG: [u8; 8] = *b"roofcnt\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(match self {
            Self::AllRoofs => 0,
            Self::NearestRoofOnly => 1,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::AllRoofs),
            1 => Ok(Self::NearestRoofOnly),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid RoofCountRule tag {v}"),
            }),
        }
    }
}

/// Height range in which the terrain counts as a roof for [`FloorQuery::layer_of_point`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TerrainRoofReach {
    /// Any terrain cover above `y + overhead_clearance_eps` counts, however high (Regia default):
    /// a point deep under a hillside is under one roof.
    #[default]
    AnyHeight,
    /// Terrain counts only within `overhead_reach`, like static roofs:
    /// `y + overhead_clearance_eps < height <= y + overhead_reach`.
    WithinOverheadReach,
}

impl StateHash for TerrainRoofReach {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match self {
            Self::AnyHeight => 0,
            Self::WithinOverheadReach => 1,
        });
    }
}

impl DetState for TerrainRoofReach {
    const STATE_TAG: [u8; 8] = *b"rofrch\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(match self {
            Self::AnyHeight => 0,
            Self::WithinOverheadReach => 1,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::AnyHeight),
            1 => Ok(Self::WithinOverheadReach),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid TerrainRoofReach tag {v}"),
            }),
        }
    }
}

/// Rule choices of [`LayeredGround`] that select between behaviors rather than tune a length.
///
/// Lengths and thresholds live in [`LayeredGroundParams`]; this record holds the decisions whose
/// shape differs between games. Every field is stored and hashed, and the defaults are Regia's own.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayeredPolicy {
    /// Free-fall encoding: the float answers, and the free-fall decision of
    /// [`LayeredGround::ground_below`] and of the two `*_after_motion` queries.
    pub free_fall: FreeFallParams,
    /// Free-fall decision of [`LayeredGround::view_span_with`]. It is separate from
    /// [`LayeredPolicy::free_fall`] because a camera span may use another edge than a body's floor.
    pub view_span_free_fall: FreeFallDecision,
    /// Rules for an attached static set without triangles or holes.
    pub empty_set: EmptySetRule,
    /// Roofs counted as layers by [`FloorQuery::layer_of_point`].
    pub roof_count: RoofCountRule,
    /// Height range of the terrain roof in the layer count.
    pub terrain_roof_reach: TerrainRoofReach,
}

impl LayeredPolicy {
    /// Regia defaults: the selection's own free-fall result decides everywhere, an empty static set
    /// answers like no set, every roof counts, and terrain cover counts at any height.
    pub const REGIA: LayeredPolicy = LayeredPolicy {
        free_fall: FreeFallParams::REGIA,
        view_span_free_fall: FreeFallDecision::Selection,
        empty_set: EmptySetRule::TerrainOnly,
        roof_count: RoofCountRule::AllRoofs,
        terrain_roof_reach: TerrainRoofReach::AnyHeight,
    };
}

impl Default for LayeredPolicy {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for LayeredPolicy {
    fn hash_into(&self, mix: &mut Mix) {
        self.free_fall.hash_into(mix);
        self.view_span_free_fall.hash_into(mix);
        self.empty_set.hash_into(mix);
        self.roof_count.hash_into(mix);
        self.terrain_roof_reach.hash_into(mix);
    }
}

impl DetState for LayeredPolicy {
    const STATE_TAG: [u8; 8] = *b"lyropol\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.free_fall.save(w);
        self.view_span_free_fall.save(w);
        self.empty_set.save(w);
        self.roof_count.save(w);
        self.terrain_roof_reach.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let free_fall = FreeFallParams::load(r)?;
        let view_span_free_fall = FreeFallDecision::load(r)?;
        let empty_set = EmptySetRule::load(r)?;
        let roof_count = RoofCountRule::load(r)?;
        let terrain_roof_reach = TerrainRoofReach::load(r)?;
        Ok(Self {
            free_fall,
            view_span_free_fall,
            empty_set,
            roof_count,
            terrain_roof_reach,
        })
    }
}

/// Internal floor-selection outcome retaining surface identity and selection rule.
#[derive(Clone, Copy, Debug)]
struct SelectedFloor {
    hit: GroundHit,
    hit_id: FloorHitId,
    kind: FloorKind,
    rule: FloorRule,
    free_fall: bool,
}

/// Layered ground query over a [`TerrainHeight`] surface, an optional [`StaticTriSet`] and an
/// optional [`BodyQueryBackend`].
///
/// When built with [`LayeredGround::new`], static triangle lookups use [`StaticTriSet`]'s built-in
/// CSR grid and [`FloorUnderRule::REGIA`] applies. When built with [`LayeredGround::with_index`],
/// every triangle lookup goes through the supplied [`TriIndex`] (such as a BVH) with
/// smallest-triangle-id tie-breaking so results are independent of index traversal order. Attach a
/// custom [`FloorUnderRule`] via [`LayeredGround::with_floor_rule`] or a [`BodyQueryBackend`] via
/// [`LayeredGround::with_bodies`] to select nearest-to-y, headroom-constrained, custom-band,
/// hard-void hole, or body-inclusive floor queries. Every query takes `&self`, mutates no saved
/// state and gives identical results at any worker count.
///
/// # Exact operation order
///
/// `y` is the queried point's height. Every value is an `f32` and every operation is one IEEE
/// operation, left associated.
///
/// **Floor selection** (behind [`LayeredGround::floor_hit`] and every query built on it):
/// 1. Without static geometry (no set attached, or an empty set under [`EmptySetRule::TerrainOnly`]),
///    the terrain height `h` at the point is the floor (`terrain: true`, up normal from the terrain
///    gradient) when the heightfield has a height there; otherwise the selection is free fall.
/// 2. With static geometry, `reach = y + step_up` and `th` the terrain height:
///    - the terrain is a candidate when it has a height, `th <= reach` holds (or the displacement
///      carry does: the terrain is displaced, its base height is `<= reach` and no static floor
///      within `reach` lies at or above that base height) and the point is outside every hole;
///    - the highest static floor at or below `reach` replaces the candidate when its height is `>= th`,
///      so static floors win equal-height ties (equal heights between static floors go to the
///      smallest triangle id). With no tag slice this is [`StaticTriSet::highest_floor_hit`].
///      With a slice, a triangle whose [`SurfaceTag`] does not support is omitted and the same
///      highest-height then smallest-id tie break runs on the rest;
///    - without a candidate, a heightfield height `th` with `y < min(low_y, th) - lost_depth` makes
///      the terrain the floor (lost-depth recovery), where `low_y` is the lowest static triangle;
///    - otherwise the selection is free fall.
/// 3. A free-fall selection reports the height `y - drop` ([`FreeFallParams::drop`]), the normal
///    `[0, 1, 0]` and `terrain: false`.
///
/// **Free-fall decision.** [`LayeredGround::ground_below`] answers `None` when the selection is free
/// fall or [`FreeFallDecision::is_free_fall`] holds for `policy.free_fall.decision`. The two
/// `*_after_motion` queries apply `policy.free_fall.decision` alone and
/// [`LayeredGround::view_span_with`] applies `policy.view_span_free_fall` alone.
/// [`FloorQuery::floor_under`] always uses the selection's own result.
///
/// **After-motion carry.** When the decision is free fall, the terrain carry ([`LayeredGround::terrain_after_motion`])
/// answers the terrain height at `to` when `from` is at or above its terrain height and neither
/// endpoint lies in a hole. The query answers `(carry_height, terrain gradient at to)` when that
/// height is greater than the selected floor height, and the plain floor answer otherwise.
///
/// **Float answers.** [`LayeredGround::floor`] answers the selected height and the terrain gradient
/// for a terrain floor or without static geometry, otherwise
/// `[-normal[0] / normal[1], -normal[2] / normal[1]]`. [`LayeredGround::floor_and_tilt`] adds the
/// ride gradient ([`LayeredGround::ride_gradient`]) and takes the footprint gradient as the tilt
/// when a terrain floor has no roof within `overhead_reach`, the ride gradient otherwise.
///
/// **View span.** [`LayeredGround::view_span_with`] answers `(f32::MIN, None)` on free fall and
/// `(terrain height, None)` without static geometry. Otherwise, when the floor is terrain, the point
/// lies more than `under_terrain_margin` below it, a static floor stands at or below
/// `floor - lower_search_drop` and the drop to it exceeds `min_cave_drop`, it answers
/// `(lower, ceiling)` with the cave terrain as the cap; else `(floor, ceiling)`. A ceiling is the
/// lowest roof within `overhead_reach` of the floor (capped by the cave terrain when present) that
/// is more than `min_ceiling_gap` above it.
///
/// **Layer count.** [`FloorQuery::layer_of_point`] follows the order written on
/// [`RoofCountRule`] and [`TerrainRoofReach`]: the roof heights sort ascending by `det_cmp`, and
/// the layer is `1` plus the number of heights more than `head_clearance` above the previous one
/// (`0` without static geometry or without a roof).
///
/// **Solid entry.** [`LayeredGround::solid_entry_with_params`] answers `det_min` of the terrain
/// march entry and the earliest static triangle hit (the smallest id on an equal parameter). Without
/// static geometry the terrain march is [`terrain_entry`]. With static geometry the march starts only
/// when the start point is at or above its terrain height, a sample is below when it is under the
/// terrain height outside holes, and the march ends without an entry once a sample that is not below
/// is under the terrain height (the segment entered the ground through a hole). The ray wrappers
/// first normalize the direction in the order written on [`RayMarchParams`].
///
/// **Surface tags.** [`LayeredGround::with_surface_tags`] attaches a slice indexed by dense
/// triangle id. A missing or short entry is [`SurfaceTag::Ground`]`(0)`, which supports.
/// [`SurfaceTag::Opening`] does not support and is skipped by floor selection. [`SurfaceTag::Hazard`]
/// supports; the id is stored and no damage is applied. With the slice absent, floor selection
/// calls [`StaticTriSet::highest_floor_hit`] and the parameterized candidate loop is unchanged.
/// [`LayeredGround::fingerprint`] mixes the slice only when it is `Some`.
///
/// **Ceiling limit.** [`LayeredGround::with_ceiling_gap`] stores an optional gap in metres between
/// the body origin and the ceiling. Hover sampling subtracts that gap from
/// [`FloorQuery::ceiling_over`] when both the gap and the ceiling height are finite. `None` does
/// not query a ceiling and does not change the controller. The gap is not part of the fingerprint.
pub struct LayeredGround<'a, T: TerrainHeight + ?Sized, I: TriIndex + ?Sized = StaticTriSet> {
    terrain: &'a T,
    surfaces: Option<&'a StaticTriSet>,
    index: Option<&'a I>,
    params: LayeredGroundParams,
    floor_rule: FloorUnderRule,
    bodies: Option<&'a dyn BodyQueryBackend>,
    mode: Mode,
    policy: LayeredPolicy,
    /// Per-triangle tags. `None` leaves every floor query on the untagged path.
    tags: Option<&'a [SurfaceTag]>,
    /// Metres kept between a hover body origin and a ceiling. `None` disables the clamp.
    ceiling_gap: Option<f32>,
}

impl<T: TerrainHeight + ?Sized, I: TriIndex + ?Sized> Clone for LayeredGround<'_, T, I> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: TerrainHeight + ?Sized, I: TriIndex + ?Sized> Copy for LayeredGround<'_, T, I> {}

impl<T: TerrainHeight + ?Sized + core::fmt::Debug, I: TriIndex + ?Sized + core::fmt::Debug> core::fmt::Debug
    for LayeredGround<'_, T, I>
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LayeredGround")
            .field("terrain", &self.terrain)
            .field("surfaces", &self.surfaces)
            .field("index", &self.index)
            .field("params", &self.params)
            .field("floor_rule", &self.floor_rule)
            .field("has_bodies", &self.bodies.is_some())
            .field("mode", &self.mode)
            .field("policy", &self.policy)
            .field("surface_tags", &self.tags.map(|tags| tags.len()))
            .field("ceiling_gap", &self.ceiling_gap)
            .finish()
    }
}

impl<'a, T: TerrainHeight + ?Sized> LayeredGround<'a, T, StaticTriSet> {
    /// Create a layered ground query over `terrain` and optional `surfaces`, using `params`.
    #[inline]
    #[must_use]
    pub fn new(terrain: &'a T, surfaces: Option<&'a StaticTriSet>, params: LayeredGroundParams) -> Self {
        Self {
            terrain,
            surfaces,
            index: None,
            params,
            floor_rule: FloorUnderRule::REGIA,
            bodies: None,
            mode: Mode::Strict,
            policy: LayeredPolicy::REGIA,
            tags: None,
            ceiling_gap: None,
        }
    }

    /// Create a layered ground query over `terrain` alone (no static triangles or holes).
    #[inline]
    #[must_use]
    pub fn terrain_only(terrain: &'a T, params: LayeredGroundParams) -> Self {
        Self {
            terrain,
            surfaces: None,
            index: None,
            params,
            floor_rule: FloorUnderRule::REGIA,
            bodies: None,
            mode: Mode::Strict,
            policy: LayeredPolicy::REGIA,
            tags: None,
            ceiling_gap: None,
        }
    }
}

impl<'a, T: TerrainHeight + ?Sized, I: TriIndex + ?Sized> LayeredGround<'a, T, I> {
    /// Create a layered ground query whose static triangles in `surfaces` are reached through an
    /// external [`TriIndex`] `index`.
    #[inline]
    #[must_use]
    pub fn with_index(
        terrain: &'a T,
        surfaces: &'a StaticTriSet,
        index: &'a I,
        params: LayeredGroundParams,
    ) -> Self {
        Self {
            terrain,
            surfaces: Some(surfaces),
            index: Some(index),
            params,
            floor_rule: FloorUnderRule::REGIA,
            bodies: None,
            mode: Mode::Strict,
            policy: LayeredPolicy::REGIA,
            tags: None,
            ceiling_gap: None,
        }
    }

    /// Attach per-triangle [`SurfaceTag`] values indexed by dense triangle id.
    ///
    /// Entries past the slice, and every triangle when this is not called, are untagged ground.
    /// The slice is not copied. Floor selection skips tags that do not support only while the
    /// slice is attached.
    #[inline]
    #[must_use]
    pub fn with_surface_tags(mut self, tags: &'a [SurfaceTag]) -> Self {
        self.tags = Some(tags);
        self
    }

    /// Keep `gap` metres between a hover body origin and a ceiling.
    ///
    /// `gap` of `0.0` allows the origin to meet the ceiling. A non-finite gap is stored and then
    /// ignored by hover sampling, which requires a finite gap and a finite ceiling height.
    /// Omitting this leaves the hover controller's vertical step unchanged.
    #[inline]
    #[must_use]
    pub fn with_ceiling_gap(mut self, gap: f32) -> Self {
        self.ceiling_gap = Some(gap);
        self
    }

    /// The attached tag slice, if any.
    #[inline]
    #[must_use]
    pub fn surface_tags(&self) -> Option<&'a [SurfaceTag]> {
        self.tags
    }

    /// The hover ceiling gap in metres, if a ceiling clamp was requested.
    #[inline]
    #[must_use]
    pub fn ceiling_gap(&self) -> Option<f32> {
        self.ceiling_gap
    }

    /// Configure the parameterized [`FloorUnderRule`] used by [`FloorQuery::floor_under`].
    #[inline]
    #[must_use]
    pub fn with_floor_rule(mut self, rule: FloorUnderRule) -> Self {
        self.floor_rule = rule;
        self
    }

    /// Attach a read-only [`BodyQueryBackend`] for rules with [`FloorBodyPolicy::Include`].
    #[inline]
    #[must_use]
    pub fn with_bodies(mut self, bodies: &'a dyn BodyQueryBackend) -> Self {
        self.bodies = Some(bodies);
        self
    }

    /// Set the execution [`Mode`] forwarded to attached body queries.
    #[inline]
    #[must_use]
    pub fn with_mode(mut self, mode: Mode) -> Self {
        self.mode = mode;
        self
    }

    /// Replace the [`LayeredPolicy`] rule choices ([`LayeredPolicy::REGIA`] by default).
    #[inline]
    #[must_use]
    pub fn with_policy(mut self, policy: LayeredPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// The active [`LayeredPolicy`].
    #[inline]
    #[must_use]
    pub fn policy(&self) -> LayeredPolicy {
        self.policy
    }

    /// The active [`FloorUnderRule`].
    #[inline]
    #[must_use]
    pub fn floor_rule(&self) -> FloorUnderRule {
        self.floor_rule
    }

    /// The underlying terrain height surface.
    #[inline]
    #[must_use]
    pub fn terrain(&self) -> &'a T {
        self.terrain
    }

    /// The optional static triangle set.
    #[inline]
    #[must_use]
    pub fn surfaces(&self) -> Option<&'a StaticTriSet> {
        self.surfaces
    }

    /// Parameters governing floor reach, slopes, lost-depth recovery and ray marches.
    #[inline]
    #[must_use]
    pub fn params(&self) -> LayeredGroundParams {
        self.params
    }

    /// Combine a terrain fingerprint with the attached static triangle set's fingerprint (if any).
    ///
    /// A tag slice is mixed after that pair, and only when the slice is `Some`, so an untagged
    /// ground keeps the historical fingerprint. The ceiling gap is a query option and is not mixed.
    #[inline]
    #[must_use]
    pub fn fingerprint(&self, terrain_fp: u64) -> u64 {
        let mut hash = combine_fingerprints(terrain_fp, self.surfaces.map(StaticTriSet::fingerprint));
        if let Some(tags) = self.tags {
            hash = fnv1a_extend(hash, &[2u8]);
            hash = fnv1a_extend(hash, &(tags.len() as u64).to_le_bytes());
            for tag in tags {
                hash = fnv1a_extend(hash, &tag.fingerprint_bytes());
            }
        }
        hash
    }

    /// The attached static set when the layered rules apply to it: `None` when nothing is attached,
    /// and also when the attached set has no triangles and no holes under
    /// [`EmptySetRule::TerrainOnly`], so that such a set answers exactly like no set.
    fn layered_surfaces(&self) -> Option<&'a StaticTriSet> {
        self.surfaces.filter(|s| {
            !(self.policy.empty_set == EmptySetRule::TerrainOnly && s.is_empty() && s.hole_count() == 0)
        })
    }

    // --- StaticTriSet dispatch helpers (CSR grid vs external TriIndex) ---

    fn highest_floor_hit(
        &self,
        s: &StaticTriSet,
        x: f32,
        z: f32,
        reach: f32,
    ) -> Option<(f32, [f32; 3], u32)> {
        match self.index {
            None => s.highest_floor_hit(x, z, reach),
            Some(idx) => {
                let mut scratch = Vec::new();
                s.highest_floor_hit_with(&IndexRef(idx), x, z, reach, &mut scratch)
            }
        }
    }

    /// Highest supporting floor at or below `reach`.
    ///
    /// With no tag slice, or when every in-reach hit supports, this is [`Self::highest_floor_hit`].
    /// Otherwise openings are dropped and the remaining hits use the same tie break: higher height,
    /// then smaller triangle id. A triangle height is at least its lowest vertex, so the
    /// `lo[1] > reach` reject inside `highest_floor_hit` drops the same hits as `h > reach`.
    fn highest_support_hit(
        &self,
        s: &StaticTriSet,
        x: f32,
        z: f32,
        reach: f32,
    ) -> Option<(f32, [f32; 3], u32)> {
        if self.tags.is_none() {
            return self.highest_floor_hit(s, x, z, reach);
        }
        let mut hits = Vec::new();
        self.floor_hits_at(s, x, z, &mut hits);
        let blocked = hits
            .iter()
            .any(|&(height, _, id)| height <= reach && !self.tri_tag(id).supports());
        if !blocked {
            return self.highest_floor_hit(s, x, z, reach);
        }
        let mut best: Option<(f32, [f32; 3], u32)> = None;
        for &(height, normal, id) in &hits {
            if height > reach || !self.tri_tag(id).supports() {
                continue;
            }
            let take = match best {
                None => true,
                Some((best_h, _, best_id)) => height > best_h || (height == best_h && id < best_id),
            };
            if take {
                best = Some((height, normal, id));
            }
        }
        best
    }

    fn tri_tag(&self, id: u32) -> SurfaceTag {
        match self.tags {
            None => SurfaceTag::Ground(0),
            Some(tags) => tags.get(id as usize).copied().unwrap_or(SurfaceTag::Ground(0)),
        }
    }

    fn tag_for_hit(&self, hit_id: FloorHitId) -> SurfaceTag {
        match hit_id {
            FloorHitId::Triangle(id) => self.tri_tag(id),
            FloorHitId::Body(id) => self
                .bodies
                .map(|backend| backend.floor_motion(id).tag)
                .filter(|tag| !tag.is_untagged())
                .unwrap_or(SurfaceTag::Ground(0)),
            FloorHitId::Terrain | FloorHitId::Support(_) => SurfaceTag::Ground(0),
        }
    }

    /// Tag, vertical centre-of-mass rise (m/s) and optional ceiling limit (m) for `sample`.
    ///
    /// Rise is `0` unless the sample is a body floor. The ceiling limit is `None` unless a finite
    /// gap was set and [`FloorQuery::ceiling_over`] returns a finite height. Untagged ground with
    /// no gap and no body hit returns `(Ground(0), 0, None)`.
    pub(crate) fn hover_annotation(
        &self,
        sample: &FloorSample,
        pos: [f32; 3],
    ) -> (SurfaceTag, f32, Option<f32>) {
        let mut tag = self.tag_for_hit(sample.hit_id);
        let mut rise = 0.0;
        if let FloorHitId::Body(id) = sample.hit_id
            && let Some(backend) = self.bodies
        {
            let motion = backend.floor_motion(id);
            rise = motion.linear[1];
            if !motion.tag.is_untagged() {
                tag = motion.tag;
            }
        }
        (tag, rise, self.ceiling_limit([pos[0], pos[2]], pos[1]))
    }

    /// Body-origin ceiling, `ceiling_over - gap`, or `None` when the clamp is off or not finite.
    pub(crate) fn ceiling_limit(&self, xz: [f32; 2], y: f32) -> Option<f32> {
        let gap = self.ceiling_gap.filter(|gap| gap.is_finite())?;
        let ceiling = self.ceiling_over(xz, y)?;
        let limit = ceiling - gap;
        limit.is_finite().then_some(limit)
    }

    /// Whether the highest in-reach floor triangle, including openings, is an opening.
    ///
    /// `None` tags return `false` without a triangle scan. The winning triangle is the greatest
    /// height at or below `pos[1] + step_up`, then the smallest id.
    pub(crate) fn opening_in_reach(&self, pos: [f32; 3]) -> bool {
        if self.tags.is_none() {
            return false;
        }
        let Some(surfaces) = self.layered_surfaces() else {
            return false;
        };
        let reach = pos[1] + self.params.step_up;
        let mut hits = Vec::new();
        self.floor_hits_at(surfaces, pos[0], pos[2], &mut hits);
        let mut best: Option<(f32, u32)> = None;
        for &(height, _, id) in &hits {
            if height > reach {
                continue;
            }
            let take = match best {
                None => true,
                Some((best_h, best_id)) => height > best_h || (height == best_h && id < best_id),
            };
            if take {
                best = Some((height, id));
            }
        }
        best.is_some_and(|(_, id)| self.tri_tag(id) == SurfaceTag::Opening)
    }

    /// Host tag at `pos`, reporting an in-reach opening even when the selected support is lower
    /// or the query is free fall.
    ///
    /// Untagged ground with no body backend returns [`SurfaceTag::Ground`]`(0)` without a sample.
    pub(crate) fn hover_surface_at(&self, pos: [f32; 3]) -> SurfaceTag {
        if self.tags.is_none() && self.bodies.is_none() {
            return SurfaceTag::Ground(0);
        }
        if self.opening_in_reach(pos) {
            return SurfaceTag::Opening;
        }
        self.floor_under([pos[0], pos[2]], pos[1])
            .map(|sample| self.tag_for_hit(sample.hit_id))
            .unwrap_or_default()
    }

    fn standing_floor(&self, s: &StaticTriSet, x: f32, z: f32, reach: f32) -> Option<f32> {
        match self.index {
            None => s.standing_floor(x, z, reach),
            Some(idx) => {
                let mut scratch = Vec::new();
                s.standing_floor_with(&IndexRef(idx), x, z, reach, &mut scratch)
            }
        }
    }

    fn overhead(&self, s: &StaticTriSet, x: f32, z: f32, y: f32, reach: f32) -> Option<f32> {
        match self.index {
            None => s.overhead(x, z, y, reach),
            Some(idx) => {
                let mut scratch = Vec::new();
                s.overhead_with(&IndexRef(idx), x, z, y, reach, &mut scratch)
            }
        }
    }

    fn segment_hit(
        &self,
        s: &StaticTriSet,
        p0: [f32; 3],
        d: [f32; 3],
        scratch: &mut Vec<u32>,
    ) -> Option<f32> {
        match self.index {
            None => s.segment_hit(p0, d, scratch),
            Some(idx) => s.segment_hit_with(&IndexRef(idx), p0, d, scratch),
        }
    }

    fn floor_hits_at(&self, s: &StaticTriSet, x: f32, z: f32, out: &mut Vec<(f32, [f32; 3], u32)>) {
        match self.index {
            None => s.floor_hits_at(x, z, out),
            Some(idx) => {
                let mut scratch = Vec::new();
                s.floor_hits_at_with(&IndexRef(idx), x, z, &mut scratch, out);
            }
        }
    }

    /// Heights of every roof triangle over `(x, z)`: a floor, or a walkable triangle facing down.
    ///
    /// Both the CSR grid and an attached [`TriIndex`] use the slack-margin square and the roof
    /// test of [`StaticTriSet::overhead`], so a tolerated edge reports the same roofs either way.
    fn roof_heights_at(&self, s: &StaticTriSet, x: f32, z: f32, out: &mut Vec<f32>) {
        match self.index {
            None => s.roof_heights_at(x, z, out),
            Some(idx) => {
                let mut scratch = Vec::new();
                s.roof_heights_at_with(&IndexRef(idx), x, z, &mut scratch, out);
            }
        }
    }

    /// Whether the terrain heightfield at `p` is reachable from `p[1]`: either at or below
    /// `reach`, or carried upward by an active displacement field ([`TerrainHeight::displaced`])
    /// while the undisplaced base height is within `reach` and no static floor lies between the
    /// base height and `reach`.
    fn terrain_in_reach(&self, s: &StaticTriSet, p: [f32; 3], terrain_h: f32, reach: f32) -> bool {
        if terrain_h <= reach {
            return true;
        }
        if !self.terrain.displaced() {
            return false;
        }
        let Some(base) = self.terrain.base_height(p[0], p[2]) else {
            return false;
        };
        let between = if self.tags.is_none() {
            self.highest_floor_hit(s, p[0], p[2], reach)
        } else {
            self.highest_support_hit(s, p[0], p[2], reach)
        };
        base <= reach && between.is_none_or(|(h, _, _)| h < base)
    }

    fn terrain_grad(&self, x: f32, z: f32) -> [f32; 2] {
        self.terrain.gradient(x, z).unwrap_or([0.0, 0.0])
    }

    fn terrain_footprint_grad(&self, x: f32, z: f32) -> [f32; 2] {
        self.terrain.footprint_gradient(x, z).unwrap_or([0.0, 0.0])
    }

    /// Core layered floor pick retaining kind, hit id and selection rule (the "Floor selection"
    /// order on [`LayeredGround`]).
    fn select_floor(&self, p: [f32; 3]) -> SelectedFloor {
        let Some(s) = self.layered_surfaces() else {
            if let Some(h) = self.terrain.height(p[0], p[2]) {
                let n = slope_normal(self.terrain_grad(p[0], p[2]));
                return SelectedFloor {
                    hit: GroundHit {
                        height: h,
                        normal: n,
                        terrain: true,
                    },
                    hit_id: FloorHitId::Terrain,
                    kind: FloorKind::Terrain,
                    rule: FloorRule::TerrainOnly,
                    free_fall: false,
                };
            }
            return SelectedFloor {
                hit: GroundHit {
                    height: p[1] - self.policy.free_fall.drop,
                    normal: [0.0, 1.0, 0.0],
                    terrain: false,
                },
                hit_id: FloorHitId::Terrain,
                kind: FloorKind::Surface,
                rule: FloorRule::TerrainOnly,
                free_fall: true,
            };
        };

        let reach = p[1] + self.params.step_up;
        let terrain_h = self.terrain.height(p[0], p[2]);
        let mut best: Option<SelectedFloor> = None;

        if let Some(th) = terrain_h
            && self.terrain_in_reach(s, p, th, reach)
            && !s.in_hole(p[0], p[2])
        {
            best = Some(SelectedFloor {
                hit: GroundHit {
                    height: th,
                    normal: [0.0, 1.0, 0.0],
                    terrain: true,
                },
                hit_id: FloorHitId::Terrain,
                kind: FloorKind::Terrain,
                rule: FloorRule::TerrainInReach,
                free_fall: false,
            });
        }

        // Static surface floors win ties with terrain (e.g. a bridge deck flush with a cliff lip).
        // Untagged ground keeps `highest_floor_hit`. A tag slice drops openings first.
        let tri_hit = if self.tags.is_none() {
            self.highest_floor_hit(s, p[0], p[2], reach)
        } else {
            self.highest_support_hit(s, p[0], p[2], reach)
        };
        if let Some((h, n, id)) = tri_hit
            && best.is_none_or(|b| h >= b.hit.height)
        {
            best = Some(SelectedFloor {
                hit: GroundHit {
                    height: h,
                    normal: n,
                    terrain: false,
                },
                hit_id: FloorHitId::Triangle(id),
                kind: FloorKind::Surface,
                rule: FloorRule::SurfaceInReach,
                free_fall: false,
            });
        }

        if let Some(mut b) = best {
            if b.hit.terrain {
                b.hit.normal = slope_normal(self.terrain_grad(p[0], p[2]));
            }
            return b;
        }

        if let Some(th) = terrain_h
            && p[1] < det_min(s.low_y(), th) - self.params.lost_depth
        {
            return SelectedFloor {
                hit: GroundHit {
                    height: th,
                    normal: slope_normal(self.terrain_grad(p[0], p[2])),
                    terrain: true,
                },
                hit_id: FloorHitId::Terrain,
                kind: FloorKind::Recovered,
                rule: FloorRule::LostDepthRecovery,
                free_fall: false,
            };
        }

        SelectedFloor {
            hit: GroundHit {
                height: p[1] - self.policy.free_fall.drop,
                normal: [0.0, 1.0, 0.0],
                terrain: false,
            },
            hit_id: FloorHitId::Terrain,
            kind: FloorKind::Surface,
            rule: FloorRule::SurfaceInReach,
            free_fall: true,
        }
    }

    /// [`LayeredGround::floor`] for the floor selection of `p` that was already computed.
    fn floor_of(&self, p: [f32; 3], sel: &SelectedFloor) -> (f32, [f32; 2]) {
        let hit = sel.hit;
        if self.layered_surfaces().is_none() || hit.terrain {
            return (hit.height, self.terrain_grad(p[0], p[2]));
        }
        let n = hit.normal;
        (hit.height, [-n[0] / n[1], -n[2] / n[1]])
    }

    /// [`LayeredGround::floor_and_tilt`] for the floor selection of `p` that was already computed.
    fn floor_and_tilt_of(&self, p: [f32; 3], sel: &SelectedFloor) -> (f32, [f32; 2], [f32; 2]) {
        let hit = sel.hit;
        let Some(s) = self.layered_surfaces() else {
            return (
                hit.height,
                self.terrain_grad(p[0], p[2]),
                self.terrain_footprint_grad(p[0], p[2]),
            );
        };
        let ride = self.ride_gradient(p, hit.height);
        let open = hit.terrain
            && self
                .overhead(s, p[0], p[2], p[1], self.params.overhead_reach)
                .is_none();
        let tilt = if open {
            self.terrain_footprint_grad(p[0], p[2])
        } else {
            ride
        };
        (hit.height, ride, tilt)
    }

    /// Ground hit at `p` (`[x, y, z]`, meters): picks the highest reachable terrain or static
    /// floor, recovers lost bodies below every surface and terrain onto terrain, or reports the
    /// free-fall height `p[1] - drop` ([`FreeFallParams::drop`]) when nothing is in reach.
    #[must_use]
    pub fn floor_hit(&self, p: [f32; 3]) -> GroundHit {
        self.select_floor(p).hit
    }

    /// Ground below `pos` (`[x, y, z]`), returning `None` when in free fall or without ground.
    ///
    /// Free fall is the selection's own result or [`FreeFallDecision::is_free_fall`] on
    /// `policy.free_fall.decision`; a real floor far below `pos` is still a floor under the Regia
    /// default.
    #[must_use]
    pub fn ground_below(&self, pos: [f32; 3]) -> Option<GroundHit> {
        let sel = self.select_floor(pos);
        if sel.free_fall
            || self
                .policy
                .free_fall
                .decision
                .is_free_fall(sel.free_fall, sel.hit.height, pos[1])
        {
            None
        } else {
            Some(sel.hit)
        }
    }

    /// Ground height and slope `(dh/dx, dh/dz)` at `p` (`[x, y, z]`, meters).
    ///
    /// Without static surfaces this reads the terrain height and gradient directly. With static
    /// surfaces, terrain hits return the terrain gradient and triangle hits return
    /// `(-n.x / n.y, -n.z / n.y)`.
    #[must_use]
    pub fn floor(&self, p: [f32; 3]) -> (f32, [f32; 2]) {
        let sel = self.select_floor(p);
        self.floor_of(p, &sel)
    }

    /// Terrain height at `to` when a body started at or above terrain at `from` and neither
    /// endpoint is inside a terrain hole.
    ///
    /// Keeps an above-terrain body on the terrain layer during a displacement into a hillside
    /// whose rise exceeds `step_up`, without overriding valid lower tunnel floors. Answers `None`
    /// without static geometry.
    #[must_use]
    pub fn terrain_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> Option<f32> {
        let surfaces = self.layered_surfaces()?;
        let from_h = self.terrain.height(from[0], from[2])?;
        if from[1] >= from_h && !surfaces.in_hole(from[0], from[2]) && !surfaces.in_hole(to[0], to[2]) {
            self.terrain.height(to[0], to[2])
        } else {
            None
        }
    }

    /// [`LayeredGround::floor`] at `to`, applying post-motion terrain carry if `to` fell into free
    /// fall (by `policy.free_fall.decision`) after moving from above-terrain `from`.
    #[must_use]
    pub fn floor_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2]) {
        let sel = self.select_floor(to);
        let floor = self.floor_of(to, &sel);
        if self
            .policy
            .free_fall
            .decision
            .is_free_fall(sel.free_fall, sel.hit.height, to[1])
            && let Some(height) = self.terrain_after_motion(from, to)
            && height > floor.0
        {
            (height, self.terrain_grad(to[0], to[2]))
        } else {
            floor
        }
    }

    /// The height of [`LayeredGround::floor_after_motion`] alone, bit for bit: the same floor
    /// selection and terrain carry without the gradient or footprint-tilt samples.
    #[must_use]
    pub fn floor_height_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> f32 {
        let sel = self.select_floor(to);
        let floor = sel.hit.height;
        if self
            .policy
            .free_fall
            .decision
            .is_free_fall(sel.free_fall, sel.hit.height, to[1])
            && let Some(height) = self.terrain_after_motion(from, to)
            && height > floor
        {
            height
        } else {
            floor
        }
    }

    /// [`LayeredGround::floor_and_tilt`] at `to`, applying post-motion terrain carry if `to` fell
    /// into free fall (by `policy.free_fall.decision`) after moving from above-terrain `from`.
    #[must_use]
    pub fn floor_and_tilt_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2], [f32; 2]) {
        let sel = self.select_floor(to);
        let floor = self.floor_and_tilt_of(to, &sel);
        if self
            .policy
            .free_fall
            .decision
            .is_free_fall(sel.free_fall, sel.hit.height, to[1])
            && let Some(height) = self.terrain_after_motion(from, to)
            && height > floor.0
        {
            (
                height,
                self.terrain_grad(to[0], to[2]),
                self.terrain_footprint_grad(to[0], to[2]),
            )
        } else {
            floor
        }
    }

    /// Floor height, kink-aware ride gradient ([`LayeredGround::ride_gradient`]) and body-tilt
    /// gradient at `p`.
    ///
    /// On open terrain (no surfaces, or terrain floor with nothing overhead within
    /// `overhead_reach`), the tilt follows [`TerrainHeight::footprint_gradient`]. Under a roof or
    /// on a static floor, the tilt follows the ride gradient.
    #[must_use]
    pub fn floor_and_tilt(&self, p: [f32; 3]) -> (f32, [f32; 2], [f32; 2]) {
        let sel = self.select_floor(p);
        self.floor_and_tilt_of(p, &sel)
    }

    /// Kink-aware ride slope `(dh/dx, dh/dz)` at `p` given its floor height `floor_y`.
    ///
    /// On open ground (no surfaces, or a terrain floor with nothing overhead within
    /// `overhead_reach`), returns [`TerrainHeight::gradient`] bit for bit. Under a roof or on a
    /// static floor, evaluates central/one-sided differences of [`LayeredGround::floor`] across
    /// `±params.ride_base`, rejecting drop-offs beyond `params.ride_fall` and taking the gentler
    /// side across kinks exceeding `params.ride_kink`.
    #[must_use]
    pub fn ride_gradient(&self, p: [f32; 3], floor_y: f32) -> [f32; 2] {
        let Some(s) = self.layered_surfaces() else {
            return self.terrain_grad(p[0], p[2]);
        };
        let hit = self.floor_hit(p);
        if hit.terrain
            && self
                .overhead(s, p[0], p[2], p[1], self.params.overhead_reach)
                .is_none()
        {
            return self.terrain_grad(p[0], p[2]);
        }
        if !(floor_y.is_finite() && floor_y > p[1] - self.params.ride_fall) {
            return [0.0, 0.0];
        }
        let base = self.params.ride_base;
        let kink = self.params.ride_kink;
        let fall = self.params.ride_fall;
        let axis = |dx: f32, dz: f32| {
            let hp = self.floor([p[0] + dx, p[1], p[2] + dz]).0;
            let hm = self.floor([p[0] - dx, p[1], p[2] - dz]).0;
            ride_axis(floor_y, hp, hm, p[1], base, kink, fall)
        };
        [axis(base, 0.0), axis(0.0, base)]
    }

    /// Earliest parameter `t` in `[0, 1]` where the segment `p0 + t * d` meets solid ground:
    /// either the terrain heightfield outside holes or any static surface triangle.
    ///
    /// Without static geometry this is [`terrain_entry`], so a segment starting under the surface
    /// enters it at once. With static geometry the terrain march starts only at or above the
    /// surface and stops once the segment is under the terrain (the "Solid entry" order on
    /// [`LayeredGround`]). Uses [`RayMarchParams::from`] on `self.params`.
    #[must_use]
    pub fn solid_entry(&self, p0: [f32; 3], d: [f32; 3]) -> Option<f32> {
        self.solid_entry_with_params(p0, d, RayMarchParams::from(self.params))
    }

    /// [`LayeredGround::solid_entry`] with explicit [`RayMarchParams`].
    #[must_use]
    pub fn solid_entry_with_params(
        &self,
        p0: [f32; 3],
        d: [f32; 3],
        ray_params: RayMarchParams,
    ) -> Option<f32> {
        let Some(s) = self.layered_surfaces() else {
            return terrain_entry(Some(self.terrain), p0, d, ray_params);
        };
        if !(ray_params.step.is_finite() && ray_params.step > 0.0) {
            return None;
        }
        let below = |t: f32| {
            let p = add3(p0, scale3(d, t));
            self.terrain.height(p[0], p[2]).is_some_and(|h| p[1] < h) && !s.in_hole(p[0], p[2])
        };
        let over = |t: f32| {
            let p = add3(p0, scale3(d, t));
            self.terrain.height(p[0], p[2]).is_none_or(|h| p[1] >= h)
        };
        let mut best = None;
        if over(0.0) {
            let skip_run = |i: usize, j: usize, steps: usize| self.terrain.above_run(p0, d, i, j, steps);
            best = march_step_bisect(d, ray_params, below, skip_run, over);
        }
        let mut scratch = Vec::new();
        match (best, self.segment_hit(s, p0, d, &mut scratch)) {
            (Some(a), Some(b)) => Some(det_min(a, b)),
            (a, b) => a.or(b),
        }
    }

    /// Raycast from `origin` along `direction` (normalized internally) up to `range` meters
    /// against both terrain and static triangles, returning `(distance, hit_point)`.
    ///
    /// Rejects non-positive/non-finite ranges, non-finite inputs, and directions whose squared
    /// length is not greater than `params.min_dir_len2` of the [`RayMarchParams`] in use.
    #[must_use]
    pub fn terrain_ray(&self, origin: [f32; 3], direction: [f32; 3], range: f32) -> Option<(f32, [f32; 3])> {
        self.terrain_ray_with_params(origin, direction, range, RayMarchParams::from(self.params))
    }

    /// [`LayeredGround::terrain_ray`] with explicit [`RayMarchParams`].
    ///
    /// Exact order: `d = normalize_ray_segment(origin, direction, range, ray_params.min_dir_len2)`;
    /// `t = solid_entry_with_params(origin, d, ray_params)`; `distance = t * range`;
    /// `point = add3(origin, scale3(d, t))`.
    #[must_use]
    pub fn terrain_ray_with_params(
        &self,
        origin: [f32; 3],
        direction: [f32; 3],
        range: f32,
        ray_params: RayMarchParams,
    ) -> Option<(f32, [f32; 3])> {
        let d = normalize_ray_segment(origin, direction, range, ray_params.min_dir_len2)?;
        let t = self.solid_entry_with_params(origin, d, ray_params)?;
        let distance = t * range;
        let point = add3(origin, scale3(d, t));
        (distance.is_finite() && point.iter().all(|v| v.is_finite())).then_some((distance, point))
    }

    /// Floor and optional ceiling `(floor_y, ceiling_y)` a camera at `pos` (`[x, y, z]`) should
    /// stay between, using `threshold` as the minimum drop below a terrain roof for an underlying
    /// cave floor to take over.
    ///
    /// Uses `params.overhead_clearance_eps` as the under-terrain margin, `params.step_up` as the
    /// lower-floor search offset, and `ViewSpanParams::REGIA.min_ceiling_gap` as the minimum
    /// ceiling gap. Returns `(f32::MIN, None)` when there is no floor.
    #[must_use]
    pub fn view_span(&self, pos: [f32; 3], threshold: f32) -> (f32, Option<f32>) {
        self.view_span_with(
            pos,
            ViewSpanParams {
                min_ceiling_gap: ViewSpanParams::REGIA.min_ceiling_gap,
                under_terrain_margin: self.params.overhead_clearance_eps,
                lower_search_drop: self.params.step_up,
                min_cave_drop: threshold,
            },
        )
    }

    /// [`LayeredGround::view_span`] with explicit [`ViewSpanParams`] (the "View span" order on
    /// [`LayeredGround`], with the free-fall decision of `policy.view_span_free_fall`).
    #[must_use]
    pub fn view_span_with(&self, pos: [f32; 3], span_params: ViewSpanParams) -> (f32, Option<f32>) {
        let [x, y, z] = pos;
        let Some(s) = self.layered_surfaces() else {
            return match self.terrain.height(x, z) {
                Some(h) => (h, None),
                None => (f32::MIN, None),
            };
        };
        let sel = self.select_floor(pos);
        if self
            .policy
            .view_span_free_fall
            .is_free_fall(sel.free_fall, sel.hit.height, y)
        {
            return (f32::MIN, None);
        }
        let hit = sel.hit;
        let ceiling = |floor: f32, cap: Option<f32>| {
            let over = self.overhead(s, x, z, floor, self.params.overhead_reach);
            let c = match (over, cap) {
                (Some(a), Some(b)) => Some(det_min(a, b)),
                (a, b) => a.or(b),
            };
            c.filter(|c| c.is_finite() && *c > floor + span_params.min_ceiling_gap)
        };
        if hit.terrain
            && y < hit.height - span_params.under_terrain_margin
            && let Some(lower) = self.standing_floor(s, x, z, hit.height - span_params.lower_search_drop)
            && hit.height - lower > span_params.min_cave_drop
        {
            return (lower, ceiling(lower, Some(hit.height)));
        }
        (hit.height, ceiling(hit.height, None))
    }

    /// Parameterized multi-level `floor_under(xz, y)` implementing the exact rule family documented
    /// on [`crate::query::floor::FloorUnderParams`].
    ///
    /// When `rule.is_default_fast_path()` holds, executes the exact default fast path bit for bit.
    /// Takes `&self`, mutates no saved state and gives identical results in [`Mode::Strict`] and
    /// [`Mode::Fast`].
    #[must_use]
    pub fn floor_under_with(
        &self,
        xz: [f32; 2],
        y: f32,
        rule: &FloorUnderRule,
        bodies: Option<&dyn BodyQueryBackend>,
        mode: Mode,
    ) -> Option<FloorSample> {
        // Trace level: character controllers call this several times per body per tick.
        let _span = tracing::trace_span!("phys_core.query.floor_under").entered();
        let layered = self.layered_surfaces();
        if rule.is_default_fast_path() {
            let sel = self.select_floor([xz[0], y, xz[1]]);
            if sel.free_fall {
                return None;
            }
            let layer = match sel.kind {
                FloorKind::Terrain | FloorKind::Recovered if layered.is_none() => 0,
                _ => self.compute_layer(xz[0], sel.hit.height, xz[1]),
            };
            return Some(FloorSample {
                y: sel.hit.height,
                normal: sel.hit.normal,
                kind: sel.kind,
                layer,
                hit_id: sel.hit_id,
                rule: sel.rule,
            });
        }

        let [x, z] = xz;
        if !(x.is_finite() && z.is_finite() && y.is_finite()) {
            return None;
        }
        let rp = rule.params;
        let raw_above = rp.search_above.unwrap_or(self.params.step_up);
        let above = if raw_above.is_finite() && raw_above > 0.0 {
            raw_above
        } else {
            0.0
        };
        let max_y = y + above;
        let min_y = if rp.search_below.is_infinite() && rp.search_below.is_sign_positive() {
            f32::NEG_INFINITY
        } else if rp.search_below.is_finite() && rp.search_below > 0.0 {
            y - rp.search_below
        } else {
            y
        };

        let in_hole = layered.is_some_and(|s| s.in_hole(x, z));
        let suppress_terrain = in_hole
            && matches!(
                rp.hole_policy,
                FloorHolePolicy::SuppressTerrain | FloorHolePolicy::HardVoid
            );

        let mut candidates: Vec<FloorSample> = Vec::new();
        let terrain_h = self.terrain.height(x, z);

        // 1. Terrain candidate.
        if !suppress_terrain && let Some(th) = terrain_h {
            let terrain_allowed = match layered {
                None => th >= min_y && th <= max_y,
                Some(s) => {
                    let carried = self.terrain_in_reach(s, [x, y, z], th, max_y);
                    th >= min_y && (th <= max_y || carried)
                }
            };
            if terrain_allowed {
                let layer = if layered.is_none() {
                    0
                } else {
                    self.compute_layer(x, th, z)
                };
                let floor_rule = if layered.is_none() {
                    FloorRule::TerrainOnly
                } else {
                    FloorRule::TerrainInReach
                };
                candidates.push(FloorSample {
                    y: th,
                    normal: slope_normal(self.terrain_grad(x, z)),
                    kind: FloorKind::Terrain,
                    layer,
                    hit_id: FloorHitId::Terrain,
                    rule: floor_rule,
                });
            }
        }

        // 2. Static triangle surface candidates inside [min_y, max_y].
        if let Some(s) = layered {
            let mut hits = Vec::new();
            self.floor_hits_at(s, x, z, &mut hits);
            for &(h, n, id) in &hits {
                if self.tags.is_some() && !self.tri_tag(id).supports() {
                    continue;
                }
                if h >= min_y && h <= max_y {
                    candidates.push(FloorSample {
                        y: h,
                        normal: n,
                        kind: FloorKind::Surface,
                        layer: self.compute_layer(x, h, z),
                        hit_id: FloorHitId::Triangle(id),
                        rule: FloorRule::SurfaceInReach,
                    });
                }
            }
        }

        // 3. Body floor candidates inside [min_y, max_y].
        if let FloorBodyPolicy::Include {
            min_normal_y,
            layer_mask,
            exclude_body,
            include_static,
            include_dynamic,
            include_kinematic,
        } = rp.body_policy
            && let Some(backend) = bodies
        {
            let mut body_hits = Vec::new();
            probe_body_floors(
                backend,
                BodyFloorProbe {
                    xz,
                    min_y,
                    max_y,
                    min_normal_y,
                    layer_mask,
                    exclude_body,
                    body_types: BodyTypeMask {
                        static_bodies: include_static,
                        dynamic_bodies: include_dynamic,
                        kinematic_bodies: include_kinematic,
                    },
                    mode,
                },
                &mut body_hits,
            );
            for hit in body_hits {
                let layer = self.compute_layer(x, hit.point.y, z);
                candidates.push(FloorSample {
                    y: hit.point.y,
                    normal: hit.normal.to_array(),
                    kind: FloorKind::Body,
                    layer,
                    hit_id: FloorHitId::Body(hit.stable_id),
                    rule: FloorRule::BodyInReach,
                });
            }
        }

        // 4. Canonical descending-height candidate order.
        let tie_policy = rp.tie_policy;
        candidates.sort_by(|a, b| cmp_floor_candidates_desc(a, b, tie_policy));

        // 5. Escape-hatch hook.
        if let Some(hook) = rule.custom_hook {
            return (hook.0)(xz, y, &candidates).map(|mut s| {
                if s.rule != FloorRule::CustomHook {
                    s.rule = FloorRule::CustomHook;
                }
                s
            });
        }

        // 6. Layer-mode dispatch.
        match rp.layer_mode {
            FloorLayerMode::HighestBelow => {
                if let Some(&first) = candidates.first() {
                    return Some(first);
                }
                if rp.allow_lost_depth_recovery
                    && rp.hole_policy != FloorHolePolicy::HardVoid
                    && let Some(s) = layered
                    && let Some(th) = terrain_h
                    && y < det_min(s.low_y(), th) - self.params.lost_depth
                {
                    return Some(FloorSample {
                        y: th,
                        normal: slope_normal(self.terrain_grad(x, z)),
                        kind: FloorKind::Recovered,
                        layer: self.compute_layer(x, th, z),
                        hit_id: FloorHitId::Terrain,
                        rule: FloorRule::LostDepthRecovery,
                    });
                }
                None
            }
            FloorLayerMode::Nearest => {
                let mut best: Option<(f32, FloorSample)> = None;
                for &cand in &candidates {
                    let dist = (cand.y - y).abs();
                    let better = match best {
                        None => true,
                        Some((bd, bs)) => {
                            let ord = det_cmp(dist, bd);
                            ord == core::cmp::Ordering::Less
                                || (ord == core::cmp::Ordering::Equal
                                    && cmp_floor_candidates_desc(&cand, &bs, tie_policy)
                                        == core::cmp::Ordering::Less)
                        }
                    };
                    if better {
                        best = Some((dist, cand));
                    }
                }
                best.map(|(_, mut s)| {
                    s.rule = FloorRule::NearestBand;
                    s
                })
            }
            FloorLayerMode::HighestWithHeadroom { min_headroom } => {
                let req = if min_headroom.is_finite() && min_headroom > 0.0 {
                    min_headroom
                } else {
                    0.0
                };
                for mut cand in candidates {
                    let fits = match self.ceiling_over(xz, cand.y) {
                        None => true,
                        Some(ceil_y) => ceil_y - cand.y >= req,
                    };
                    if fits {
                        cand.rule = FloorRule::HeadroomFit;
                        return Some(cand);
                    }
                }
                None
            }
        }
    }

    /// Compute the multi-level layer index of a point at `(x, y, z)` (the "Layer count" order on
    /// [`LayeredGround`]).
    fn compute_layer(&self, x: f32, y: f32, z: f32) -> u32 {
        let Some(s) = self.layered_surfaces() else {
            return 0;
        };
        let eps = self.params.overhead_clearance_eps;
        let lo = y + eps;
        let hi = y + self.params.overhead_reach;
        let mut roofs = Vec::new();
        let in_reach = |h: f32| h > lo && h <= hi;
        match self.policy.roof_count {
            RoofCountRule::AllRoofs => {
                let mut hits = Vec::new();
                self.roof_heights_at(s, x, z, &mut hits);
                roofs.extend(hits.into_iter().filter(|&h| in_reach(h)));
            }
            RoofCountRule::NearestRoofOnly => {
                let mut floor_hits = Vec::new();
                self.floor_hits_at(s, x, z, &mut floor_hits);
                for &(h, _, _) in &floor_hits {
                    if in_reach(h) {
                        roofs.push(h);
                    }
                }
                if let Some(oh) = self.overhead(s, x, z, y, self.params.overhead_reach)
                    && !roofs
                        .iter()
                        .any(|&r| (r - oh).abs() <= self.params.head_clearance)
                {
                    roofs.push(oh);
                }
            }
        }
        if !s.in_hole(x, z)
            && let Some(th) = self.terrain.height(x, z)
            && th > lo
        {
            let terrain_counts = match self.policy.terrain_roof_reach {
                TerrainRoofReach::AnyHeight => true,
                TerrainRoofReach::WithinOverheadReach => th <= hi,
            };
            if terrain_counts {
                roofs.push(th);
            }
        }
        if roofs.is_empty() {
            return 0;
        }
        roofs.sort_by(|a, b| det_cmp(*a, *b));
        let mut layers = 1u32;
        let mut prev = roofs[0];
        for &r in &roofs[1..] {
            if r - prev > self.params.head_clearance {
                layers = layers.saturating_add(1);
                prev = r;
            }
        }
        layers
    }
}

/// Thin adapter allowing `&I` for `I: TriIndex + ?Sized` to be passed where `T: TriIndex` is
/// expected by [`StaticTriSet`]'s `_with` methods.
struct IndexRef<'a, I: TriIndex + ?Sized>(&'a I);

impl<I: TriIndex + ?Sized> TriIndex for IndexRef<'_, I> {
    fn query_box(&self, lo: [f32; 3], hi: [f32; 3], out: &mut Vec<u32>) {
        self.0.query_box(lo, hi, out);
    }

    fn query_column(&self, x: f32, z: f32, out: &mut Vec<u32>) {
        self.0.query_column(x, z, out);
    }

    fn any_in_box(&self, lo: [f32; 3], hi: [f32; 3], visit: &mut dyn FnMut(u32) -> bool) -> bool {
        self.0.any_in_box(lo, hi, visit)
    }
}

impl<T: TerrainHeight + ?Sized, I: TriIndex + ?Sized> FloorQuery for LayeredGround<'_, T, I> {
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        self.floor_under_with(xz, y, &self.floor_rule, self.bodies, self.mode)
    }

    fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample> {
        let y = self.terrain.height(xz[0], xz[1])?;
        let normal = slope_normal(self.terrain_grad(xz[0], xz[1]));
        Some(FloorSample {
            y,
            normal,
            kind: FloorKind::Terrain,
            layer: 0,
            hit_id: FloorHitId::Terrain,
            rule: FloorRule::RawGrid,
        })
    }

    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        let [x, z] = xz;
        let Some(s) = self.layered_surfaces() else {
            let th = self.terrain.height(x, z)?;
            return Some(FloorSample {
                y: th,
                normal: slope_normal(self.terrain_grad(x, z)),
                kind: FloorKind::Terrain,
                layer: 0,
                hit_id: FloorHitId::Terrain,
                rule: FloorRule::TerrainOnly,
            });
        };

        let mut best: Option<(f32, FloorSample)> = None;
        if !s.in_hole(x, z)
            && let Some(th) = self.terrain.height(x, z)
        {
            let dist = (th - y).abs();
            best = Some((
                dist,
                FloorSample {
                    y: th,
                    normal: slope_normal(self.terrain_grad(x, z)),
                    kind: FloorKind::Terrain,
                    layer: self.compute_layer(x, th, z),
                    hit_id: FloorHitId::Terrain,
                    rule: FloorRule::TerrainInReach,
                },
            ));
        }

        let mut hits = Vec::new();
        self.floor_hits_at(s, x, z, &mut hits);
        for &(h, n, id) in &hits {
            if self.tags.is_some() && !self.tri_tag(id).supports() {
                continue;
            }
            let dist = (h - y).abs();
            let better = match best {
                None => true,
                Some((bd, bs)) => {
                    dist < bd
                        || (dist == bd
                            && (h > bs.y
                                || (h == bs.y
                                    && match bs.hit_id {
                                        FloorHitId::Terrain | FloorHitId::Body(_) => true,
                                        FloorHitId::Triangle(bid) => id < bid,
                                        FloorHitId::Support(_) => false,
                                    })))
                }
            };
            if better {
                best = Some((
                    dist,
                    FloorSample {
                        y: h,
                        normal: n,
                        kind: FloorKind::Surface,
                        layer: self.compute_layer(x, h, z),
                        hit_id: FloorHitId::Triangle(id),
                        rule: FloorRule::SurfaceInReach,
                    },
                ));
            }
        }
        best.map(|(_, sample)| sample)
    }

    fn rest_floor(&self, xz: [f32; 2], y: f32, hull_clearance: f32) -> Option<FloorSample> {
        let [x, z] = xz;
        let clearance = if hull_clearance.is_finite() && hull_clearance > 0.0 {
            hull_clearance
        } else {
            0.0
        };
        let Some(s) = self.layered_surfaces() else {
            let th = self.terrain.base_height(x, z)?;
            return Some(FloorSample {
                y: th,
                normal: slope_normal(self.terrain_grad(x, z)),
                kind: FloorKind::Terrain,
                layer: 0,
                hit_id: FloorHitId::Terrain,
                rule: FloorRule::TerrainOnly,
            });
        };

        let reach = y + self.params.step_up;
        let fits = |floor_y: f32| -> bool {
            match self.ceiling_over(xz, floor_y) {
                None => true,
                Some(ceil_y) => ceil_y - floor_y >= clearance,
            }
        };

        let mut best_reachable: Option<FloorSample> = None;
        let mut best_any: Option<FloorSample> = None;
        let consider = |slot: &mut Option<FloorSample>, cand: FloorSample| {
            let better = match *slot {
                None => true,
                Some(cur) => {
                    cand.y > cur.y
                        || (cand.y == cur.y
                            && match (cand.hit_id, cur.hit_id) {
                                (FloorHitId::Triangle(_), FloorHitId::Terrain) => true,
                                (FloorHitId::Triangle(a), FloorHitId::Triangle(b)) => a < b,
                                _ => false,
                            })
                }
            };
            if better {
                *slot = Some(cand);
            }
        };

        if !s.in_hole(x, z)
            && let Some(th) = self.terrain.base_height(x, z)
        {
            let sample = FloorSample {
                y: th,
                normal: slope_normal(self.terrain_grad(x, z)),
                kind: FloorKind::Terrain,
                layer: self.compute_layer(x, th, z),
                hit_id: FloorHitId::Terrain,
                rule: FloorRule::TerrainInReach,
            };
            if fits(th) {
                consider(&mut best_any, sample);
                if th <= reach {
                    consider(&mut best_reachable, sample);
                }
            }
        }

        let mut hits = Vec::new();
        self.floor_hits_at(s, x, z, &mut hits);
        for &(h, n, id) in &hits {
            if self.tags.is_some() && !self.tri_tag(id).supports() {
                continue;
            }
            if !fits(h) {
                continue;
            }
            let sample = FloorSample {
                y: h,
                normal: n,
                kind: FloorKind::Surface,
                layer: self.compute_layer(x, h, z),
                hit_id: FloorHitId::Triangle(id),
                rule: FloorRule::SurfaceInReach,
            };
            consider(&mut best_any, sample);
            if h <= reach {
                consider(&mut best_reachable, sample);
            }
        }

        best_reachable.or(best_any).or_else(|| self.raw_ground(xz))
    }

    fn ceiling_over(&self, xz: [f32; 2], y: f32) -> Option<f32> {
        let [x, z] = xz;
        let s = self.layered_surfaces()?;
        let surf_ceil = self.overhead(s, x, z, y, self.params.overhead_reach);
        let lo = y + self.params.overhead_clearance_eps;
        let hi = y + self.params.overhead_reach;
        let terrain_ceil = if !s.in_hole(x, z) {
            self.terrain.height(x, z).filter(|&th| th > lo && th <= hi)
        } else {
            None
        };
        match (surf_ceil, terrain_ceil) {
            (Some(a), Some(b)) => Some(det_min(a, b)),
            (a, b) => a.or(b),
        }
    }

    fn layer_of_point(&self, pos: [f32; 3]) -> u32 {
        self.compute_layer(pos[0], pos[1], pos[2])
    }

    fn surface_tag(&self, sample: &FloorSample) -> SurfaceTag {
        self.tag_for_hit(sample.hit_id)
    }
}

/// Canonical descending-height total order over [`FloorSample`] candidates:
///
/// 1. Higher elevation first (`det_cmp(b.y, a.y)`).
/// 2. Static geometry (`Terrain`, `Surface`, `Support`, `Recovered`) strictly before `Body`.
/// 3. Between static `Surface` and `Terrain`, [`FloorTiePolicy`] decides.
/// 4. Ascending hit identifier within the same kind.
fn cmp_floor_candidates_desc(
    a: &FloorSample,
    b: &FloorSample,
    tie_policy: FloorTiePolicy,
) -> core::cmp::Ordering {
    let source_rank = |k: FloorKind| -> u8 {
        match k {
            FloorKind::Body => 1,
            FloorKind::Terrain | FloorKind::Surface | FloorKind::Support | FloorKind::Recovered => 0,
        }
    };
    let static_kind_rank = |k: FloorKind| -> u8 {
        match (tie_policy, k) {
            (FloorTiePolicy::SurfaceBeforeTerrain, FloorKind::Surface) => 0,
            (FloorTiePolicy::SurfaceBeforeTerrain, FloorKind::Support) => 1,
            (FloorTiePolicy::SurfaceBeforeTerrain, FloorKind::Terrain | FloorKind::Recovered) => 2,
            (FloorTiePolicy::TerrainBeforeSurface, FloorKind::Terrain | FloorKind::Recovered) => 0,
            (FloorTiePolicy::TerrainBeforeSurface, FloorKind::Surface) => 1,
            (FloorTiePolicy::TerrainBeforeSurface, FloorKind::Support) => 2,
            (_, FloorKind::Body) => 3,
        }
    };
    let id_key = |id: FloorHitId| -> (u8, u64) {
        match id {
            FloorHitId::Terrain => (0, 0),
            FloorHitId::Triangle(t) => (1, u64::from(t)),
            FloorHitId::Support(s) => (2, u64::from(s)),
            FloorHitId::Body(b) => (3, b),
        }
    };
    det_cmp(b.y, a.y)
        .then_with(|| source_rank(a.kind).cmp(&source_rank(b.kind)))
        .then_with(|| static_kind_rank(a.kind).cmp(&static_kind_rank(b.kind)))
        .then_with(|| id_key(a.hit_id).cmp(&id_key(b.hit_id)))
}

#[cfg(test)]
mod tests {
    use super::{
        EmptySetRule, FreeFallDecision, FreeFallParams, LayeredPolicy, RoofCountRule, TerrainRoofReach,
    };
    use crate::hash::StateHash;
    use crate::state::{self, DetState, DetStateError, DetWriter};

    #[test]
    fn policy_records_round_trip_and_hash_their_fields() {
        let regia = LayeredPolicy::REGIA;
        let other = LayeredPolicy {
            free_fall: FreeFallParams::HEIGHT_SENTINEL,
            view_span_free_fall: FreeFallDecision::StrictlyBelow { threshold: 999.0 },
            empty_set: EmptySetRule::Layered,
            roof_count: RoofCountRule::NearestRoofOnly,
            terrain_roof_reach: TerrainRoofReach::WithinOverheadReach,
        };
        for policy in [regia, other] {
            let bytes = state::snapshot(&policy, 11).expect("snap");
            let (_, back): (u64, LayeredPolicy) = state::restore(&bytes).expect("restore");
            assert_eq!(policy, back);
            assert_eq!(policy.state_hash(), back.state_hash());
        }
        assert_ne!(regia.state_hash(), other.state_hash());
        // Every rule field changes the hash on its own.
        let variants = [
            LayeredPolicy {
                free_fall: FreeFallParams {
                    drop: 999.0,
                    ..FreeFallParams::REGIA
                },
                ..regia
            },
            LayeredPolicy {
                free_fall: FreeFallParams::HEIGHT_SENTINEL,
                ..regia
            },
            LayeredPolicy {
                view_span_free_fall: FreeFallDecision::StrictlyBelow { threshold: 1.0 },
                ..regia
            },
            LayeredPolicy {
                empty_set: EmptySetRule::Layered,
                ..regia
            },
            LayeredPolicy {
                roof_count: RoofCountRule::NearestRoofOnly,
                ..regia
            },
            LayeredPolicy {
                terrain_roof_reach: TerrainRoofReach::WithinOverheadReach,
                ..regia
            },
        ];
        for variant in variants {
            assert_ne!(variant.state_hash(), regia.state_hash(), "{variant:?}");
        }
    }

    #[test]
    fn free_fall_decision_edges() {
        let y = 1000.0;
        let at_or_below = FreeFallDecision::AtOrBelow { threshold: 999.0 };
        let strictly_below = FreeFallDecision::StrictlyBelow { threshold: 999.0 };
        assert!(at_or_below.is_free_fall(false, y - 999.0, y));
        assert!(!strictly_below.is_free_fall(false, y - 999.0, y));
        assert!(strictly_below.is_free_fall(false, y - 1000.0, y));
        assert!(FreeFallDecision::Selection.is_free_fall(true, y, y));
        assert!(!FreeFallDecision::Selection.is_free_fall(false, y - 1.0e6, y));
    }

    #[test]
    fn policy_codec_refuses_unknown_tags() {
        fn framed(tag: [u8; 8], body: &[u8]) -> Vec<u8> {
            let mut w = DetWriter::new();
            w.raw(body);
            state::frame(state::SnapshotKind::State, tag, 1, 0, w).expect("frame")
        }
        fn bad<T: core::fmt::Debug>(r: Result<T, DetStateError>) {
            assert_eq!(r.expect_err("unknown tag").code(), "bad_value");
        }
        bad(state::restore::<FreeFallDecision>(&framed(
            FreeFallDecision::STATE_TAG,
            &[7],
        )));
        bad(state::restore::<EmptySetRule>(&framed(
            EmptySetRule::STATE_TAG,
            &[7],
        )));
        bad(state::restore::<RoofCountRule>(&framed(
            RoofCountRule::STATE_TAG,
            &[7],
        )));
        bad(state::restore::<TerrainRoofReach>(&framed(
            TerrainRoofReach::STATE_TAG,
            &[7],
        )));
        // A nested unknown rule inside the policy record is refused the same way.
        let mut w = DetWriter::new();
        FreeFallParams::REGIA.save(&mut w);
        FreeFallDecision::Selection.save(&mut w);
        w.u8(7);
        let bytes =
            state::frame(state::SnapshotKind::State, LayeredPolicy::STATE_TAG, 1, 0, w).expect("frame");
        let err = state::restore::<LayeredPolicy>(&bytes).expect_err("unknown empty-set rule");
        assert_eq!(err.code(), "bad_value");
    }
}
