// SPDX-License-Identifier: MPL-2.0
//! Ground query adapters connecting legged foot placement to [`FloorQuery`] and
//! [`LayeredGround`] (ADR-15581).
//!
//! Foot placement queries [`GaitGround`] at world `(x, z)` near an expected floor height within a
//! vertical search band. Built-in adapters cover:
//!
//! - [`FloorQueryGround`]: wraps any [`FloorQuery`] implementation (terrain, static bridges, ramps,
//!   tunnels, caves) under a selectable [`FloorQueryMode`].
//! - [`LayeredGaitGround`]: wraps [`LayeredGround`] directly through
//!   [`LayeredGround::floor_under_with`], supporting [`FloorLayerMode::Nearest`], custom
//!   [`FloorHolePolicy`], [`FloorTiePolicy`], and [`FloorBodyPolicy`] so feet can step onto static,
//!   kinematic, or dynamic obstacle bodies as well as multi-level decks and tunnel floors.
//! - [`FlatGround`], [`HeightFnGround`], and [`ClosureGround`]: lightweight synthetic grounds for
//!   tests and simple environments.
//!
//! [`FootholdHook`] provides a deterministic escape hatch for game-specific foothold filtering
//! (for example, vetoing hazardous terrain cells or surface tags).

use crate::det_math::Mode;
use crate::geom::TerrainHeight;
use crate::geom::tri_index::TriIndex;
use crate::geom::tris::StaticTriSet;
use crate::hash::{Mix, StateHash};
use crate::query::floor::{
    FloorBodyPolicy, FloorHitId, FloorHolePolicy, FloorKind, FloorLayerMode, FloorQuery, FloorSample,
    FloorTiePolicy, FloorUnderParams, FloorUnderRule,
};
use crate::query::layered::LayeredGround;
use crate::query::unified::BodyQueryBackend;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// World up normal `[0, 1, 0]`.
pub const UP: [f32; 3] = [0.0, 1.0, 0.0];

/// Result of a single foot-placement ground query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GaitGroundHit {
    /// World floor height along `+Y`, meters.
    pub y: f32,
    /// Outward surface normal (any nonzero finite vector; the stepper normalizes it).
    pub normal: [f32; 3],
    /// Surface category returned by the floor query.
    pub kind: FloorKind,
    /// Multi-level layer index (`0` open outdoor ground; `1..` under one or more roofs).
    pub layer: u32,
    /// Surface element identifier (terrain, static triangle, support shape, or body).
    pub hit_id: FloorHitId,
}

impl GaitGroundHit {
    /// Build a ground hit directly from a [`FloorSample`].
    #[inline]
    #[must_use]
    pub const fn from_floor_sample(sample: FloorSample) -> Self {
        Self {
            y: sample.y,
            normal: sample.normal,
            kind: sample.kind,
            layer: sample.layer,
            hit_id: sample.hit_id,
        }
    }

    /// Build a terrain hit at height `y` with surface normal `normal` on layer `0`.
    #[inline]
    #[must_use]
    pub const fn terrain(y: f32, normal: [f32; 3]) -> Self {
        Self {
            y,
            normal,
            kind: FloorKind::Terrain,
            layer: 0,
            hit_id: FloorHitId::Terrain,
        }
    }
}

/// Deterministic ground interface sampled by the legged gait stepper.
///
/// `expected_y` is where the walker expects its floor (`body_height_target - clearance`), and
/// `band` is the half-height of the vertical acceptance window around `expected_y`. Returning
/// `None` indicates missing ground (void, cliff drop, outside search band) and is handled as a
/// foothold refusal or hanging foot rather than an error.
pub trait GaitGround {
    /// Query the floor under world `(x, z)` near `expected_y` within `band`.
    fn sample(&self, x: f32, z: f32, expected_y: f32, band: f32) -> Option<GaitGroundHit>;

    /// Lowest overhead ceiling above `y` at world `(x, z)`, or `None` under open sky.
    fn ceiling_over(&self, _x: f32, _z: f32, _y: f32) -> Option<f32> {
        None
    }
}

/// Which [`FloorQuery`] lookup [`FloorQueryGround`] invokes for each foot sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum FloorQueryMode {
    /// Pick the floor in the column closest in height to `expected_y`
    /// ([`FloorQuery::nearest_floor`]). Best default for multi-level tunnels and bridges.
    #[default]
    NearestFloor,
    /// Pick the highest reachable floor under `expected_y + band` ([`FloorQuery::floor_under`]).
    FloorUnder,
    /// Read the raw heightfield directly, ignoring static surfaces and holes
    /// ([`FloorQuery::raw_ground`]).
    RawGrid,
    /// Pick the highest floor fitting `hull_clearance` meters of headroom
    /// ([`FloorQuery::rest_floor`]).
    RestFloor {
        /// Minimum vertical headroom required above the floor, meters.
        hull_clearance: f32,
    },
}

impl StateHash for FloorQueryMode {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::NearestFloor => mix.u64(0),
            Self::FloorUnder => mix.u64(1),
            Self::RawGrid => mix.u64(2),
            Self::RestFloor { hull_clearance } => {
                mix.u64(3);
                hull_clearance.hash_into(mix);
            }
        }
    }
}

impl DetState for FloorQueryMode {
    const STATE_TAG: [u8; 8] = *b"gfqmode\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match *self {
            Self::NearestFloor => w.u8(0),
            Self::FloorUnder => w.u8(1),
            Self::RawGrid => w.u8(2),
            Self::RestFloor { hull_clearance } => {
                w.u8(3);
                w.f32(hull_clearance);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::NearestFloor),
            1 => Ok(Self::FloorUnder),
            2 => Ok(Self::RawGrid),
            3 => Ok(Self::RestFloor {
                hull_clearance: r.f32()?,
            }),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FloorQueryMode tag {v}"),
            }),
        }
    }
}

/// Adapter that feeds any [`FloorQuery`] into the legged gait stepper.
#[derive(Clone, Copy)]
pub struct FloorQueryGround<'a, Q: FloorQuery + ?Sized> {
    /// Underlying multi-level floor query.
    pub query: &'a Q,
    /// Lookup strategy used per foot sample.
    pub mode: FloorQueryMode,
}

impl<'a, Q: FloorQuery + ?Sized> FloorQueryGround<'a, Q> {
    /// Wrap `query` with [`FloorQueryMode::NearestFloor`].
    #[inline]
    #[must_use]
    pub const fn new(query: &'a Q) -> Self {
        Self {
            query,
            mode: FloorQueryMode::NearestFloor,
        }
    }

    /// Select a specific [`FloorQueryMode`].
    #[inline]
    #[must_use]
    pub const fn with_mode(mut self, mode: FloorQueryMode) -> Self {
        self.mode = mode;
        self
    }
}

impl<Q: FloorQuery + ?Sized> GaitGround for FloorQueryGround<'_, Q> {
    fn sample(&self, x: f32, z: f32, expected_y: f32, band: f32) -> Option<GaitGroundHit> {
        let xz = [x, z];
        let sample = match self.mode {
            FloorQueryMode::NearestFloor => self.query.nearest_floor(xz, expected_y),
            FloorQueryMode::FloorUnder => {
                let probe_y = if band.is_finite() {
                    expected_y + band
                } else {
                    expected_y
                };
                self.query.floor_under(xz, probe_y)
            }
            FloorQueryMode::RawGrid => self.query.raw_ground(xz),
            FloorQueryMode::RestFloor { hull_clearance } => {
                self.query.rest_floor(xz, expected_y, hull_clearance)
            }
        };
        sample.map(GaitGroundHit::from_floor_sample)
    }

    fn ceiling_over(&self, x: f32, z: f32, y: f32) -> Option<f32> {
        self.query.ceiling_over([x, z], y)
    }
}

/// Adapter over [`LayeredGround`] using [`LayeredGround::floor_under_with`] so feet query terrain,
/// static bridges/ramps/tunnels, and optional body obstacles in one canonical pass.
pub struct LayeredGaitGround<'a, T: TerrainHeight + ?Sized, I: TriIndex + ?Sized = StaticTriSet> {
    /// Layered ground instance.
    pub ground: &'a LayeredGround<'a, T, I>,
    /// Base rule parameters; `search_above` and `search_below` are filled from the gait's `band`
    /// unless overridden in `rule.params`.
    pub rule: FloorUnderRule,
    /// Optional body backend for stepping onto static, kinematic, or dynamic obstacle bodies.
    pub bodies: Option<&'a dyn BodyQueryBackend>,
    /// Determinism mode forwarded to [`LayeredGround::floor_under_with`].
    pub mode: Mode,
    /// When true, override `rule.params.search_above` and `search_below` with each query's `band`.
    pub bind_band: bool,
}

impl<'a, T: TerrainHeight + ?Sized, I: TriIndex + ?Sized> LayeredGaitGround<'a, T, I> {
    /// Wrap `ground` with highest-in-band layered selection ([`FloorLayerMode::HighestBelow`]
    /// bounded by `band` above and below `expected_y`), surface-before-terrain tie breaking,
    /// terrain holes suppressed, and no lost-depth recovery across voids.
    ///
    /// Highest-in-band selection lets feet step up onto raised curbs, ramps, decks, and body
    /// obstacles inside `[expected_y - band, expected_y + band]` while ignoring overhead bridges
    /// or ceilings above `expected_y + band`.
    #[must_use]
    pub fn new(ground: &'a LayeredGround<'a, T, I>, mode: Mode) -> Self {
        let params = FloorUnderParams {
            layer_mode: FloorLayerMode::HighestBelow,
            search_above: None,
            search_below: f32::INFINITY,
            hole_policy: FloorHolePolicy::SuppressTerrain,
            tie_policy: FloorTiePolicy::SurfaceBeforeTerrain,
            body_policy: FloorBodyPolicy::Exclude,
            allow_lost_depth_recovery: false,
        };
        Self {
            ground,
            rule: FloorUnderRule::from_params(params),
            bodies: None,
            mode,
            bind_band: true,
        }
    }

    /// Wrap `ground` with nearest-elevation layered selection ([`FloorLayerMode::Nearest`]),
    /// useful for tightly stacked decks whose vertical separation is smaller than `band`.
    #[must_use]
    pub fn nearest(ground: &'a LayeredGround<'a, T, I>, mode: Mode) -> Self {
        let mut out = Self::new(ground, mode);
        out.rule.params.layer_mode = FloorLayerMode::Nearest;
        out
    }

    /// Attach a [`BodyQueryBackend`] and enable [`FloorBodyPolicy`] so feet can step onto body
    /// obstacles (boxes, debris, platforms).
    #[must_use]
    pub fn with_bodies(mut self, bodies: &'a dyn BodyQueryBackend, policy: FloorBodyPolicy) -> Self {
        self.bodies = Some(bodies);
        self.rule.params.body_policy = policy;
        self
    }

    /// Replace the [`FloorUnderRule`] used per sample.
    #[must_use]
    pub fn with_rule(mut self, rule: FloorUnderRule, bind_band: bool) -> Self {
        self.rule = rule;
        self.bind_band = bind_band;
        self
    }
}

impl<T: TerrainHeight + ?Sized, I: TriIndex + ?Sized> GaitGround for LayeredGaitGround<'_, T, I> {
    fn sample(&self, x: f32, z: f32, expected_y: f32, band: f32) -> Option<GaitGroundHit> {
        let mut rule = self.rule;
        if self.bind_band {
            if band.is_finite() {
                rule.params.search_above = Some(band);
                rule.params.search_below = band;
            } else {
                rule.params.search_above = Some(1.0e6);
                rule.params.search_below = f32::INFINITY;
            }
        }
        self.ground
            .floor_under_with([x, z], expected_y, &rule, self.bodies, self.mode)
            .map(GaitGroundHit::from_floor_sample)
    }

    fn ceiling_over(&self, x: f32, z: f32, y: f32) -> Option<f32> {
        self.ground.ceiling_over([x, z], y)
    }
}

/// Infinite flat horizontal plane at elevation `height` on layer `0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlatGround {
    /// Plane elevation along `+Y`, meters.
    pub height: f32,
}

impl FlatGround {
    /// Flat plane at `y = 0.0`.
    pub const ZERO: Self = Self { height: 0.0 };

    /// Flat plane at `y = height`.
    #[inline]
    #[must_use]
    pub const fn new(height: f32) -> Self {
        Self { height }
    }
}

impl GaitGround for FlatGround {
    fn sample(&self, _x: f32, _z: f32, _expected_y: f32, _band: f32) -> Option<GaitGroundHit> {
        Some(GaitGroundHit::terrain(self.height, UP))
    }
}

/// Height-only closure ground returning `+Y` normal on layer `0`.
#[derive(Clone, Copy)]
pub struct HeightFnGround<F: Fn(f32, f32) -> f32>(pub F);

impl<F: Fn(f32, f32) -> f32> GaitGround for HeightFnGround<F> {
    fn sample(&self, x: f32, z: f32, _expected_y: f32, _band: f32) -> Option<GaitGroundHit> {
        Some(GaitGroundHit::terrain((self.0)(x, z), UP))
    }
}

/// Full-featured closure ground accepting `(x, z, expected_y, band) -> Option<GaitGroundHit>`.
#[derive(Clone, Copy)]
pub struct ClosureGround<F: Fn(f32, f32, f32, f32) -> Option<GaitGroundHit>>(pub F);

impl<F: Fn(f32, f32, f32, f32) -> Option<GaitGroundHit>> GaitGround for ClosureGround<F> {
    fn sample(&self, x: f32, z: f32, expected_y: f32, band: f32) -> Option<GaitGroundHit> {
        (self.0)(x, z, expected_y, band)
    }
}

/// Candidate foothold details handed to [`FootholdHook`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FootholdCheckArgs {
    /// Leg index (`0..legs`).
    pub leg: usize,
    /// Candidate world foothold `[x, y, z]`, meters.
    pub point: [f32; 3],
    /// Unit outward ground normal at `point`.
    pub normal: [f32; 3],
    /// Surface category of the candidate.
    pub kind: FloorKind,
    /// Floor layer index of the candidate.
    pub layer: u32,
    /// Surface hit identifier of the candidate.
    pub hit_id: FloorHitId,
}

/// Escape-hatch foothold acceptance predicate.
///
/// Returns `true` to allow planting on the candidate or `false` to reject it (triggering the ring
/// foothold search or hold/hang fallback). Must be a pure deterministic function obeying Strict
/// arithmetic rules.
#[derive(Clone, Copy)]
pub struct FootholdHook(pub fn(&FootholdCheckArgs) -> bool);

impl core::fmt::Debug for FootholdHook {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("FootholdHook(..)")
    }
}

impl PartialEq for FootholdHook {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}
