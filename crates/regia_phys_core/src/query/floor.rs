// SPDX-License-Identifier: MPL-2.0
//! Unified multi-level floor query trait and shared answer types (spec 142 § 5).
//!
//! [`FloorQuery`] is the single floor-lookup contract shared by layered triangle-and-heightfield
//! ground ([`crate::query::layered::LayeredGround`]) and column-based floor implementations. Every
//! implementation returns [`FloorSample`] so movement, projectiles, landing arcs and camera probes
//! read one consistent answer format across terrain, bridges, ramps, tunnels and caves.
//!
//! [`GroundRule`] selects whether landing-type queries route through the full layered query
//! ([`GroundRule::Layered`], Regia's default) or read the raw heightfield directly
//! ([`GroundRule::RawGrid`]) for legacy bit-identity presets.

use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Kind of surface that answered a [`FloorQuery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloorKind {
    /// Heightfield ground (with or without active displacement).
    Terrain,
    /// Static triangle floor (bridge deck, ramp, tunnel floor, platform or cave floor).
    Surface,
    /// Caller-registered extra support shape.
    Support,
    /// Heightfield returned by lost-depth recovery after falling below every floor and terrain.
    Recovered,
    /// Rigid or kinematic body surface counted as floor under [`FloorBodyPolicy::Include`].
    Body,
}

impl StateHash for FloorKind {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            FloorKind::Terrain => 0u64,
            FloorKind::Surface => 1u64,
            FloorKind::Support => 2u64,
            FloorKind::Recovered => 3u64,
            FloorKind::Body => 4u64,
        };
        mix.u64(tag);
    }
}

impl DetState for FloorKind {
    const STATE_TAG: [u8; 8] = *b"flrkind\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let tag = match self {
            FloorKind::Terrain => 0u8,
            FloorKind::Surface => 1u8,
            FloorKind::Support => 2u8,
            FloorKind::Recovered => 3u8,
            FloorKind::Body => 4u8,
        };
        w.u8(tag);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(FloorKind::Terrain),
            1 => Ok(FloorKind::Surface),
            2 => Ok(FloorKind::Support),
            3 => Ok(FloorKind::Recovered),
            4 => Ok(FloorKind::Body),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FloorKind tag {v}"),
            }),
        }
    }
}

/// Identifier of the surface element hit by a [`FloorQuery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloorHitId {
    /// The terrain heightfield itself (no triangle id).
    Terrain,
    /// Dense `u32` triangle id inside a static triangle store.
    Triangle(u32),
    /// Caller-assigned id of an extra support shape.
    Support(u32),
    /// Stable identifier of a body counted as floor (`BodyId::index() as u64` for solver bodies).
    Body(u64),
}

impl StateHash for FloorHitId {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            FloorHitId::Terrain => mix.u64(0),
            FloorHitId::Triangle(id) => {
                mix.u64(1);
                mix.u64(u64::from(id));
            }
            FloorHitId::Support(id) => {
                mix.u64(2);
                mix.u64(u64::from(id));
            }
            FloorHitId::Body(id) => {
                mix.u64(3);
                mix.u64(id);
            }
        }
    }
}

impl DetState for FloorHitId {
    const STATE_TAG: [u8; 8] = *b"flrhitid";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match *self {
            FloorHitId::Terrain => w.u8(0),
            FloorHitId::Triangle(id) => {
                w.u8(1);
                w.u32(id);
            }
            FloorHitId::Support(id) => {
                w.u8(2);
                w.u32(id);
            }
            FloorHitId::Body(id) => {
                w.u8(3);
                w.u64(id);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(FloorHitId::Terrain),
            1 => Ok(FloorHitId::Triangle(r.u32()?)),
            2 => Ok(FloorHitId::Support(r.u32()?)),
            3 => Ok(FloorHitId::Body(r.u64()?)),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FloorHitId tag {v}"),
            }),
        }
    }
}

/// Which selection rule produced a [`FloorSample`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloorRule {
    /// No static surfaces were present; the heightfield answered directly.
    TerrainOnly,
    /// Heightfield was within step-up reach (or carried by active displacement) and outside holes.
    TerrainInReach,
    /// Highest static floor triangle within step-up reach won (surfaces win equal-height ties).
    SurfaceInReach,
    /// A caller-registered extra support shape won.
    SupportShape,
    /// Post-motion recovery kept an above-terrain body on the heightfield across a step.
    MotionCarry,
    /// Body fell below every static floor and terrain by more than `lost_depth`; recovered onto terrain.
    LostDepthRecovery,
    /// [`GroundRule::RawGrid`] bypassed static surfaces and read the raw terrain heightfield.
    RawGrid,
    /// A body surface within the search band won under [`FloorBodyPolicy::Include`].
    BodyInReach,
    /// The floor closest in elevation to `y` within the search band won ([`FloorLayerMode::Nearest`]).
    NearestBand,
    /// The highest floor in the search band meeting `min_headroom` won
    /// ([`FloorLayerMode::HighestWithHeadroom`]).
    HeadroomFit,
    /// A caller-supplied [`FloorUnderHook`] chose the floor.
    CustomHook,
}

impl StateHash for FloorRule {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            FloorRule::TerrainOnly => 0u64,
            FloorRule::TerrainInReach => 1u64,
            FloorRule::SurfaceInReach => 2u64,
            FloorRule::SupportShape => 3u64,
            FloorRule::MotionCarry => 4u64,
            FloorRule::LostDepthRecovery => 5u64,
            FloorRule::RawGrid => 6u64,
            FloorRule::BodyInReach => 7u64,
            FloorRule::NearestBand => 8u64,
            FloorRule::HeadroomFit => 9u64,
            FloorRule::CustomHook => 10u64,
        };
        mix.u64(tag);
    }
}

impl DetState for FloorRule {
    const STATE_TAG: [u8; 8] = *b"flrrule\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let tag = match self {
            FloorRule::TerrainOnly => 0u8,
            FloorRule::TerrainInReach => 1u8,
            FloorRule::SurfaceInReach => 2u8,
            FloorRule::SupportShape => 3u8,
            FloorRule::MotionCarry => 4u8,
            FloorRule::LostDepthRecovery => 5u8,
            FloorRule::RawGrid => 6u8,
            FloorRule::BodyInReach => 7u8,
            FloorRule::NearestBand => 8u8,
            FloorRule::HeadroomFit => 9u8,
            FloorRule::CustomHook => 10u8,
        };
        w.u8(tag);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(FloorRule::TerrainOnly),
            1 => Ok(FloorRule::TerrainInReach),
            2 => Ok(FloorRule::SurfaceInReach),
            3 => Ok(FloorRule::SupportShape),
            4 => Ok(FloorRule::MotionCarry),
            5 => Ok(FloorRule::LostDepthRecovery),
            6 => Ok(FloorRule::RawGrid),
            7 => Ok(FloorRule::BodyInReach),
            8 => Ok(FloorRule::NearestBand),
            9 => Ok(FloorRule::HeadroomFit),
            10 => Ok(FloorRule::CustomHook),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FloorRule tag {v}"),
            }),
        }
    }
}

/// Shared answer type returned by every [`FloorQuery`] implementation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloorSample {
    /// World-space floor elevation along `+y`, meters.
    pub y: f32,
    /// Upward-pointing unit surface normal (`normal[1] >= 0`).
    pub normal: [f32; 3],
    /// Kind of surface that answered the query.
    pub kind: FloorKind,
    /// Multi-level layer index (`0` = open outdoor surface; `1..` = under one or more roofs).
    pub layer: u32,
    /// Identifier of the hit surface element.
    pub hit_id: FloorHitId,
    /// Selection rule that fired to produce this sample.
    pub rule: FloorRule,
}

impl StateHash for FloorSample {
    fn hash_into(&self, mix: &mut Mix) {
        self.y.hash_into(mix);
        self.normal.hash_into(mix);
        self.kind.hash_into(mix);
        mix.u64(u64::from(self.layer));
        self.hit_id.hash_into(mix);
        self.rule.hash_into(mix);
    }
}

impl DetState for FloorSample {
    const STATE_TAG: [u8; 8] = *b"flrsamp\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.y);
        w.f32(self.normal[0]);
        w.f32(self.normal[1]);
        w.f32(self.normal[2]);
        self.kind.save(w);
        w.u32(self.layer);
        self.hit_id.save(w);
        self.rule.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(FloorSample {
            y: r.f32()?,
            normal: [r.f32()?, r.f32()?, r.f32()?],
            kind: FloorKind::load(r)?,
            layer: r.u32()?,
            hit_id: FloorHitId::load(r)?,
            rule: FloorRule::load(r)?,
        })
    }
}

/// Rule selecting whether a landing-type query reads the raw heightfield or the full layered floor.
///
/// Regia's default is [`GroundRule::Layered`], routing landings, projectiles, hitscans and preview
/// arcs through [`FloorQuery::floor_under`] so multi-level geometry (bridges, ramps, tunnels,
/// shafts) agrees across every caller. [`GroundRule::RawGrid`] bypasses static surfaces to match
/// legacy heightfield-only presets bit for bit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GroundRule {
    /// Read the raw terrain heightfield directly, ignoring static surfaces and holes.
    RawGrid,
    /// Route through the full layered [`FloorQuery`].
    #[default]
    Layered,
}

impl StateHash for GroundRule {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            GroundRule::RawGrid => 0u64,
            GroundRule::Layered => 1u64,
        };
        mix.u64(tag);
    }
}

impl DetState for GroundRule {
    const STATE_TAG: [u8; 8] = *b"gndrule\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let tag = match self {
            GroundRule::RawGrid => 0u8,
            GroundRule::Layered => 1u8,
        };
        w.u8(tag);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(GroundRule::RawGrid),
            1 => Ok(GroundRule::Layered),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid GroundRule tag {v}"),
            }),
        }
    }
}

/// Host classification of one floor triangle or body floor.
///
/// The id on [`SurfaceTag::Ground`] and [`SurfaceTag::Hazard`] is a host value. This crate stores
/// it and does not apply damage, friction, or a name. [`SurfaceTag::Ground`]`(0)` is the untagged
/// floor every existing query reports. [`SurfaceTag::Opening`] is an indexed triangle that is not
/// a support.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SurfaceTag {
    /// Supporting ground. `0` is the historical untagged floor.
    Ground(u16),
    /// Supporting floor whose host id names a hazard. The engine applies no effect from the id.
    Hazard(u16),
    /// Indexed triangle that must not be selected as a support.
    Opening,
}

impl Default for SurfaceTag {
    fn default() -> Self {
        Self::Ground(0)
    }
}

impl SurfaceTag {
    /// Whether a controller may stand on this tag.
    ///
    /// Only [`SurfaceTag::Opening`] refuses support. Ground and hazard tags support, including
    /// untagged [`SurfaceTag::Ground`]`(0)`.
    #[inline]
    #[must_use]
    pub const fn supports(self) -> bool {
        !matches!(self, Self::Opening)
    }

    /// Whether this is the historical untagged floor.
    #[inline]
    #[must_use]
    pub const fn is_untagged(self) -> bool {
        matches!(self, Self::Ground(0))
    }

    /// Three little-endian bytes mixed into a ground fingerprint: class, then the id.
    ///
    /// `0` is ground, `1` is hazard, `2` is an opening. This is not a snapshot format.
    #[inline]
    #[must_use]
    pub const fn fingerprint_bytes(self) -> [u8; 3] {
        match self {
            Self::Ground(id) => {
                let bytes = id.to_le_bytes();
                [0, bytes[0], bytes[1]]
            }
            Self::Hazard(id) => {
                let bytes = id.to_le_bytes();
                [1, bytes[0], bytes[1]]
            }
            Self::Opening => [2, 0, 0],
        }
    }
}

impl StateHash for SurfaceTag {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::Ground(id) => {
                mix.u64(0);
                mix.u64(u64::from(id));
            }
            Self::Hazard(id) => {
                mix.u64(1);
                mix.u64(u64::from(id));
            }
            Self::Opening => mix.u64(2),
        }
    }
}

impl DetState for SurfaceTag {
    const STATE_TAG: [u8; 8] = *b"surftag\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match *self {
            Self::Ground(id) => {
                w.u8(0);
                w.u16(id);
            }
            Self::Hazard(id) => {
                w.u8(1);
                w.u16(id);
            }
            Self::Opening => w.u8(2),
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::Ground(r.u16()?)),
            1 => Ok(Self::Hazard(r.u16()?)),
            2 => Ok(Self::Opening),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid SurfaceTag class {v}"),
            }),
        }
    }
}

/// Linear motion and host tag of a body counted as floor.
///
/// `linear` is the body's centre-of-mass velocity in metres per second, world axes, x then y then
/// z. Hover rise reads `linear[1]` only. The rim speed of a rotating platform is not derived here;
/// a host that needs it overrides [`crate::query::unified::BodyQueryBackend::floor_motion`].
/// `tag` defaults to untagged ground. The engine does not read `user_data` for a tag.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloorMotion {
    /// Centre-of-mass linear velocity, metres per second, world x, y, z.
    pub linear: [f32; 3],
    /// Host tag of this body floor. Untagged ground when the backend has no tag.
    pub tag: SurfaceTag,
}

impl Default for FloorMotion {
    fn default() -> Self {
        Self {
            linear: [0.0; 3],
            tag: SurfaceTag::Ground(0),
        }
    }
}

impl FloorMotion {
    /// Zero velocity and untagged ground.
    #[inline]
    #[must_use]
    pub const fn stationary() -> Self {
        Self {
            linear: [0.0; 3],
            tag: SurfaceTag::Ground(0),
        }
    }

    /// Centre-of-mass velocity with untagged ground.
    #[inline]
    #[must_use]
    pub const fn from_linear(linear: [f32; 3]) -> Self {
        Self {
            linear,
            tag: SurfaceTag::Ground(0),
        }
    }
}

impl StateHash for FloorMotion {
    fn hash_into(&self, mix: &mut Mix) {
        self.linear.hash_into(mix);
        self.tag.hash_into(mix);
    }
}

impl DetState for FloorMotion {
    const STATE_TAG: [u8; 8] = *b"flrmotn\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.linear[0]);
        w.f32(self.linear[1]);
        w.f32(self.linear[2]);
        self.tag.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            linear: [r.f32()?, r.f32()?, r.f32()?],
            tag: SurfaceTag::load(r)?,
        })
    }
}

/// Multi-level floor query over a world's ground geometry.
///
/// Every method takes `&self`, mutates no saved state and returns identical results at any worker
/// count.
pub trait FloorQuery {
    /// The floor a body at `(xz[0], y, xz[1])` stands on, or `None` when in free fall with no
    /// reachable floor.
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<FloorSample>;

    /// The raw heightfield floor at `xz` without static surfaces or holes, tagged
    /// [`FloorRule::RawGrid`]. Returns `None` where no heightfield exists.
    fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample>;

    /// Floor query dispatched by [`GroundRule`]: [`GroundRule::Layered`] calls
    /// [`FloorQuery::floor_under`] and [`GroundRule::RawGrid`] calls [`FloorQuery::raw_ground`].
    #[inline]
    fn floor_with_rule(&self, xz: [f32; 2], y: f32, rule: GroundRule) -> Option<FloorSample> {
        match rule {
            GroundRule::Layered => self.floor_under(xz, y),
            GroundRule::RawGrid => self.raw_ground(xz),
        }
    }

    /// Floor in the column at `xz` whose elevation is closest to `y`, or `None` when the column
    /// has no floor.
    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample>;

    /// Highest floor in the column at `xz` that fits `hull_clearance` meters of vertical headroom
    /// below any roof or ceiling, preferring floors reachable from `y` and falling back to outdoor
    /// terrain when no lower floor fits.
    fn rest_floor(&self, xz: [f32; 2], y: f32, hull_clearance: f32) -> Option<FloorSample>;

    /// Lowest roof or ceiling above `y` at `xz` within overhead reach, or `None` under open sky.
    fn ceiling_over(&self, xz: [f32; 2], y: f32) -> Option<f32>;

    /// Multi-level layer index of `pos` (`[x, y, z]` meters): `0` on open ground above all roofs,
    /// `1..` under one or more roofs or terrain cover.
    fn layer_of_point(&self, pos: [f32; 3]) -> u32;

    /// Host surface classification of an already selected floor sample.
    ///
    /// The default is untagged ground ([`SurfaceTag::Ground`]`(0)`). A query that stores a
    /// per-triangle tag slice or a body-floor tag overrides this. The tag is not part of
    /// [`FloorSample`]'s hash or snapshot.
    fn surface_tag(&self, sample: &FloorSample) -> SurfaceTag {
        let _ = sample;
        SurfaceTag::Ground(0)
    }
}

/// Which floor layer wins inside the search band of [`FloorUnderParams`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum FloorLayerMode {
    /// Highest candidate floor whose elevation lies in `[y - search_below, y + search_above]`.
    #[default]
    HighestBelow,
    /// Candidate floor in `[y - search_below, y + search_above]` minimizing `|cand.y - y|`.
    ///
    /// Exact distance ties break in favor of the higher elevation, then static before body, then
    /// [`FloorTiePolicy`], then lowest hit id.
    Nearest,
    /// Highest candidate floor in `[y - search_below, y + search_above]` with at least
    /// `min_headroom` meters of vertical clearance below any overhead ceiling (`ceiling_y - cand.y
    /// >= min_headroom`; open sky satisfies any finite headroom).
    HighestWithHeadroom {
        /// Minimum required vertical clearance between floor and overhead roof, meters.
        min_headroom: f32,
    },
}

impl StateHash for FloorLayerMode {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            FloorLayerMode::HighestBelow => mix.u64(0),
            FloorLayerMode::Nearest => mix.u64(1),
            FloorLayerMode::HighestWithHeadroom { min_headroom } => {
                mix.u64(2);
                min_headroom.hash_into(mix);
            }
        }
    }
}

impl DetState for FloorLayerMode {
    const STATE_TAG: [u8; 8] = *b"flrlmode";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match *self {
            FloorLayerMode::HighestBelow => w.u8(0),
            FloorLayerMode::Nearest => w.u8(1),
            FloorLayerMode::HighestWithHeadroom { min_headroom } => {
                w.u8(2);
                w.f32(min_headroom);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(FloorLayerMode::HighestBelow),
            1 => Ok(FloorLayerMode::Nearest),
            2 => Ok(FloorLayerMode::HighestWithHeadroom {
                min_headroom: r.f32()?,
            }),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FloorLayerMode tag {v}"),
            }),
        }
    }
}

/// How terrain holes behave in a [`FloorUnderParams`] query.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FloorHolePolicy {
    /// Suppress the terrain heightfield inside holes; static floors underneath and lost-depth
    /// recovery onto terrain remain active.
    #[default]
    SuppressTerrain,
    /// Ignore hole masks so the terrain heightfield always participates as a candidate.
    IgnoreHoles,
    /// Inside a hole, suppress the terrain heightfield and disable lost-depth recovery onto
    /// terrain (returning `None` if no static or body floor exists in the search band).
    HardVoid,
}

impl StateHash for FloorHolePolicy {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            FloorHolePolicy::SuppressTerrain => 0u64,
            FloorHolePolicy::IgnoreHoles => 1u64,
            FloorHolePolicy::HardVoid => 2u64,
        };
        mix.u64(tag);
    }
}

impl DetState for FloorHolePolicy {
    const STATE_TAG: [u8; 8] = *b"flrholep";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let tag = match self {
            FloorHolePolicy::SuppressTerrain => 0u8,
            FloorHolePolicy::IgnoreHoles => 1u8,
            FloorHolePolicy::HardVoid => 2u8,
        };
        w.u8(tag);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(FloorHolePolicy::SuppressTerrain),
            1 => Ok(FloorHolePolicy::IgnoreHoles),
            2 => Ok(FloorHolePolicy::HardVoid),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FloorHolePolicy tag {v}"),
            }),
        }
    }
}

/// Tie-breaking rule between a static floor surface and the terrain heightfield at the exact same
/// elevation. Static geometry always precedes body surfaces on exact height ties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FloorTiePolicy {
    /// Static triangle floor beats terrain on exact ties (e.g. a bridge deck flush with a cliff).
    #[default]
    SurfaceBeforeTerrain,
    /// Terrain heightfield beats a static triangle floor on exact ties.
    TerrainBeforeSurface,
}

impl StateHash for FloorTiePolicy {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            FloorTiePolicy::SurfaceBeforeTerrain => 0u64,
            FloorTiePolicy::TerrainBeforeSurface => 1u64,
        };
        mix.u64(tag);
    }
}

impl DetState for FloorTiePolicy {
    const STATE_TAG: [u8; 8] = *b"flrtiep\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let tag = match self {
            FloorTiePolicy::SurfaceBeforeTerrain => 0u8,
            FloorTiePolicy::TerrainBeforeSurface => 1u8,
        };
        w.u8(tag);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(FloorTiePolicy::SurfaceBeforeTerrain),
            1 => Ok(FloorTiePolicy::TerrainBeforeSurface),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FloorTiePolicy tag {v}"),
            }),
        }
    }
}

/// Whether bodies from a body query backend count as floor candidates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum FloorBodyPolicy {
    /// Bodies are excluded; only static terrain and surfaces count as floor.
    #[default]
    Exclude,
    /// Bodies passing the filter whose upward hit normal satisfies `normal.y >= min_normal_y`
    /// compete alongside static terrain and surfaces.
    Include {
        /// Minimum upward `normal.y` for a body hit to count as walkable floor (typically `> 0.0`,
        /// e.g. `0.5` for slopes up to 60 degrees).
        min_normal_y: f32,
        /// Layer bitmask passed to the body query backend (`u32::MAX` matches every layer).
        layer_mask: u32,
        /// Optional stable body id to skip (e.g. the querying body itself).
        exclude_body: Option<u64>,
        /// Whether static bodies are eligible.
        include_static: bool,
        /// Whether dynamic bodies are eligible.
        include_dynamic: bool,
        /// Whether kinematic bodies are eligible.
        include_kinematic: bool,
    },
}

impl FloorBodyPolicy {
    /// Include all body types on all layers whose surface normal has `normal.y >= min_normal_y`.
    #[inline]
    #[must_use]
    pub const fn include_all(min_normal_y: f32) -> Self {
        Self::Include {
            min_normal_y,
            layer_mask: u32::MAX,
            exclude_body: None,
            include_static: true,
            include_dynamic: true,
            include_kinematic: true,
        }
    }
}

impl StateHash for FloorBodyPolicy {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            FloorBodyPolicy::Exclude => mix.u64(0),
            FloorBodyPolicy::Include {
                min_normal_y,
                layer_mask,
                exclude_body,
                include_static,
                include_dynamic,
                include_kinematic,
            } => {
                mix.u64(1);
                min_normal_y.hash_into(mix);
                mix.u64(u64::from(layer_mask));
                exclude_body.hash_into(mix);
                include_static.hash_into(mix);
                include_dynamic.hash_into(mix);
                include_kinematic.hash_into(mix);
            }
        }
    }
}

impl DetState for FloorBodyPolicy {
    const STATE_TAG: [u8; 8] = *b"flrbodyp";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match *self {
            FloorBodyPolicy::Exclude => w.u8(0),
            FloorBodyPolicy::Include {
                min_normal_y,
                layer_mask,
                exclude_body,
                include_static,
                include_dynamic,
                include_kinematic,
            } => {
                w.u8(1);
                w.f32(min_normal_y);
                w.u32(layer_mask);
                match exclude_body {
                    None => w.u8(0),
                    Some(id) => {
                        w.u8(1);
                        w.u64(id);
                    }
                }
                w.bool(include_static);
                w.bool(include_dynamic);
                w.bool(include_kinematic);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(FloorBodyPolicy::Exclude),
            1 => {
                let min_normal_y = r.f32()?;
                let layer_mask = r.u32()?;
                let exclude_body = match r.u8()? {
                    0 => None,
                    1 => Some(r.u64()?),
                    v => {
                        return Err(DetStateError::BadValue {
                            detail: format!("invalid exclude_body tag {v}"),
                        });
                    }
                };
                let include_static = r.bool()?;
                let include_dynamic = r.bool()?;
                let include_kinematic = r.bool()?;
                Ok(FloorBodyPolicy::Include {
                    min_normal_y,
                    layer_mask,
                    exclude_body,
                    include_static,
                    include_dynamic,
                    include_kinematic,
                })
            }
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FloorBodyPolicy tag {v}"),
            }),
        }
    }
}

/// Parameterized rule set controlling multi-level floor resolution in
/// [`crate::query::layered::LayeredGround`].
///
/// # Exact operation order
///
/// Given query `(xz, y)` and rule parameters:
/// 1. **Search band.** Let `above = search_above.unwrap_or(params.step_up)` (non-finite or negative
///    values clamp to `0.0`), and `below = search_below` (`+inf` means unbounded below; negative or
///    NaN clamps to `0.0`). Compute `max_y = y + above` and `min_y = if below.is_finite() { y -
///    below } else { f32::NEG_INFINITY }` in single `f32` operations.
/// 2. **Candidate gathering.**
///    - *Terrain*: sampled unless `hole_policy` is [`FloorHolePolicy::SuppressTerrain`] or
///      [`FloorHolePolicy::HardVoid`] and `(xz[0], xz[1])` lies inside a static hole. Accepted when
///      `th >= min_y` and either `th <= max_y` or active displacement carry applies.
///    - *Static surfaces*: all floor triangles at `xz` whose elevation `h` satisfies `min_y <= h <=
///      max_y`.
///    - *Bodies*: when `body_policy` is [`FloorBodyPolicy::Include`] and a body backend is
///      attached, a vertical downward ray collects every filtered body hit with
///      `normal.y >= min_normal_y` and `min_y <= point.y <= max_y` (inclusive at both ends,
///      including the zero-width band `min_y == max_y`). The ray starts a clearance above
///      `max_y` (1/16 m, or four representable steps at coordinates where that is larger) and ends
///      at `min_y`, or the same clearance below it for a zero-width band. When unbounded below it
///      ends below the lowest body bound the backend reports through
///      [`crate::query::unified::BodyQueryBackend::column_extent`], and never above
///      `min(max_y, 0) - UNREPORTED_BODY_PROBE_DEPTH_M`; a backend that does not report column
///      bounds is searched only to that fixed depth
///      ([`crate::query::unified::UNREPORTED_BODY_PROBE_DEPTH_M`]). Heights whose clearance leaves
///      the finite `f32` range yield no body candidates.
/// 3. **Canonical candidate order.** Candidates sort by descending `y` (`det_cmp(b.y, a.y)`), then
///    static before body, then [`FloorTiePolicy`] (`Surface` vs `Terrain`), then ascending hit id.
/// 4. **Selection.**
///    - If a [`FloorUnderHook`] is set on [`FloorUnderRule`], it receives `(xz, y, &candidates)`
///      and its returned sample is always retagged with [`FloorRule::CustomHook`], whatever rule
///      the hook set.
///    - [`FloorLayerMode::HighestBelow`]: returns the first candidate in canonical order; if none,
///      applies lost-depth recovery onto terrain when `allow_lost_depth_recovery` is true and
///      `hole_policy != FloorHolePolicy::HardVoid`.
///    - [`FloorLayerMode::Nearest`]: picks the candidate minimizing `|cand.y - y|` (via `det_cmp`),
///      breaking exact distance ties by canonical order; tags [`FloorRule::NearestBand`].
///    - [`FloorLayerMode::HighestWithHeadroom`]: scans candidates in canonical descending-height
///      order and returns the first whose `ceiling_over(xz, cand.y)` is `None` or satisfies
///      `ceil_y - cand.y >= min_headroom`; tags [`FloorRule::HeadroomFit`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloorUnderParams {
    /// Which layer wins inside the search band.
    pub layer_mode: FloorLayerMode,
    /// Maximum distance above `y` to search, in meters. `None` uses the ground's `step_up`.
    pub search_above: Option<f32>,
    /// Maximum distance below `y` to search, in meters. `f32::INFINITY` is unbounded below for
    /// terrain, static surfaces and every body backend that reports
    /// [`crate::query::unified::BodyQueryBackend::column_extent`]; see the operation order above
    /// for backends that do not.
    pub search_below: f32,
    /// Meaning of terrain holes.
    pub hole_policy: FloorHolePolicy,
    /// Tie-break order between static floor triangles and terrain at equal elevation.
    pub tie_policy: FloorTiePolicy,
    /// Whether and which bodies count as floor.
    pub body_policy: FloorBodyPolicy,
    /// Whether lost-depth recovery onto terrain fires when no floor lies in the band.
    pub allow_lost_depth_recovery: bool,
}

impl FloorUnderParams {
    /// Neutral defaults matching [`crate::query::layered::LayeredGround::new`] bit for bit.
    pub const REGIA: Self = Self {
        layer_mode: FloorLayerMode::HighestBelow,
        search_above: None,
        search_below: f32::INFINITY,
        hole_policy: FloorHolePolicy::SuppressTerrain,
        tie_policy: FloorTiePolicy::SurfaceBeforeTerrain,
        body_policy: FloorBodyPolicy::Exclude,
        allow_lost_depth_recovery: true,
    };

    /// Whether every parameter matches [`Self::REGIA`] (used to preserve the exact fast path).
    #[inline]
    #[must_use]
    pub fn is_default_fast_path(&self) -> bool {
        matches!(self.layer_mode, FloorLayerMode::HighestBelow)
            && self.search_above.is_none()
            && self.search_below.is_infinite()
            && self.search_below.is_sign_positive()
            && self.hole_policy == FloorHolePolicy::SuppressTerrain
            && self.tie_policy == FloorTiePolicy::SurfaceBeforeTerrain
            && matches!(self.body_policy, FloorBodyPolicy::Exclude)
            && self.allow_lost_depth_recovery
    }
}

impl Default for FloorUnderParams {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for FloorUnderParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.layer_mode.hash_into(mix);
        self.search_above.hash_into(mix);
        self.search_below.hash_into(mix);
        self.hole_policy.hash_into(mix);
        self.tie_policy.hash_into(mix);
        self.body_policy.hash_into(mix);
        self.allow_lost_depth_recovery.hash_into(mix);
    }
}

impl DetState for FloorUnderParams {
    const STATE_TAG: [u8; 8] = *b"flrundrp";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.layer_mode.save(w);
        match self.search_above {
            None => w.u8(0),
            Some(v) => {
                w.u8(1);
                w.f32(v);
            }
        }
        w.f32(self.search_below);
        self.hole_policy.save(w);
        self.tie_policy.save(w);
        self.body_policy.save(w);
        w.bool(self.allow_lost_depth_recovery);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let layer_mode = FloorLayerMode::load(r)?;
        let search_above = match r.u8()? {
            0 => None,
            1 => Some(r.f32()?),
            v => {
                return Err(DetStateError::BadValue {
                    detail: format!("invalid search_above tag {v}"),
                });
            }
        };
        let search_below = r.f32()?;
        let hole_policy = FloorHolePolicy::load(r)?;
        let tie_policy = FloorTiePolicy::load(r)?;
        let body_policy = FloorBodyPolicy::load(r)?;
        let allow_lost_depth_recovery = r.bool()?;
        Ok(Self {
            layer_mode,
            search_above,
            search_below,
            hole_policy,
            tie_policy,
            body_policy,
            allow_lost_depth_recovery,
        })
    }
}

/// Caller-supplied escape-hatch selector over canonical floor candidates.
///
/// Receives `(xz, y, candidates)` where `candidates` is sorted in canonical descending-height
/// order, and returns the winning [`FloorSample`]. Implementations must obey Strict arithmetic
/// rules.
#[derive(Clone, Copy)]
pub struct FloorUnderHook(pub fn([f32; 2], f32, &[FloorSample]) -> Option<FloorSample>);

impl core::fmt::Debug for FloorUnderHook {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("FloorUnderHook(..)")
    }
}

impl PartialEq for FloorUnderHook {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl Eq for FloorUnderHook {}

/// Complete rule configuration for parameterized [`FloorQuery::floor_under`] queries: plain
/// serializable [`FloorUnderParams`] plus an optional [`FloorUnderHook`] escape hatch.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FloorUnderRule {
    /// Serializable rule parameters.
    pub params: FloorUnderParams,
    /// Optional escape-hatch selector over the sorted candidate list.
    pub custom_hook: Option<FloorUnderHook>,
}

impl FloorUnderRule {
    /// Neutral engine defaults.
    pub const REGIA: Self = Self {
        params: FloorUnderParams::REGIA,
        custom_hook: None,
    };

    /// Build a rule from `params` with no custom hook.
    #[inline]
    #[must_use]
    pub const fn from_params(params: FloorUnderParams) -> Self {
        Self {
            params,
            custom_hook: None,
        }
    }

    /// Attach a custom escape-hatch selector hook.
    #[inline]
    #[must_use]
    pub const fn with_hook(mut self, hook: FloorUnderHook) -> Self {
        self.custom_hook = Some(hook);
        self
    }

    /// True when the rule matches the default fast path with no custom hook.
    #[inline]
    #[must_use]
    pub fn is_default_fast_path(&self) -> bool {
        self.custom_hook.is_none() && self.params.is_default_fast_path()
    }
}
