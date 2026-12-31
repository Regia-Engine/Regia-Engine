// SPDX-License-Identifier: MPL-2.0
//! Deterministic 3D collision geometry pipeline: shapes, pooled world-space convex parts,
//! sphere-sphere and sphere-part tests, SAT narrow phase with separator/support caches, and the
//! sorted-cell broad phase (ADR-14145, ADR-14310).
//!
//! Submodules:
//! - [`shape`]: re-exports [`ColliderShape`] and [`Collider`] from [`crate::types`], plus world
//!   AABB bounds (`bounds_of`), [`HullRegistry`], and the temporary `ConvexPart -> Hull` adapter.
//! - [`pool`]: [`WorldPart`], [`Geom`], [`Ball`], [`Apart`], [`Skips`], swept segment-plane tests,
//!   and the cross-tick [`GeomPool`].
//! - [`pair`]: [`PairContact`], [`pair::STACK_DIRS`], [`pair::sphere_sphere`],
//!   [`pair::closest_on_segment`], and [`pair::sphere_part`].
//! - [`sat`]: [`SeparatorMemo`], [`sat::Supports`], [`sat::PairMemo`], face-and-edge SAT
//!   (`part_part_supported`), and multi-part [`sat::narrow`] / [`sat::overlap`].
//! - [`broad`]: [`broad::OrderedPairs`] trait and [`broad::SortedCellBroadphase`].
//! - [`response`]: the generic impulse response behind game hooks ([`response::ContactHooks`],
//!   [`response::ContactPolicy`], [`response::PairFilter`]) and [`response::ContactRecord`]
//!   (ADR-14454).
//! - [`step`]: the one contact-step entry point, [`step::step_contacts`].

pub mod broad;
pub mod pair;
pub mod pool;
pub mod response;
pub mod sat;
pub mod shape;
pub mod step;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::arena::EntityId;
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

pub use broad::{CellBounds, OrderedPairs, SortedCellBroadphase};
pub use pair::PairContact;
pub use pool::{Apart, Ball, Geom, GeomPool, Skips, WorldPart};
pub use response::{
    ContactCandidate, ContactHooks, ContactPolicy, ContactRecord, ContactRetention, ContactSolver,
    GroundImpactKind, HeadOnCone, HeldRestore, HullSatAllow, HullSatBody, HullSatDamage, HullSatMeta,
    HullSatParams, HullSatSolver, HullSatStats, HullSatWorld, ImpactDamageCurve, ImpactDamageKind,
    ImpactDamageMass, ImpactDamageParams, ImpactStats, NoHooks, PairFilter, PairMaterial, RecentRelief,
    ResponseParams, ResponseRule, StepParams,
};
pub use sat::{
    DEFAULT_MAX_SEPARATORS, DEFAULT_MAX_SUPPORT_PAIRS, OverlapMemo, PairMemo, SeparatingAxis, Separator,
    SeparatorMemo, Supports,
};
pub use shape::{
    Basis3, BasisPose, Collider, ColliderShape, DEFAULT_MASS, HullRegistry, bounds_of,
    convex_part_to_solver_hull, rotate,
};
pub use step::{ContactScratch, ContactStatics, ImpulseSolver, NoStatics, step_contacts};

/// Neutral default broad-phase cell size in meters.
pub const DEFAULT_CELL_SIZE: f32 = 8.0;

/// Hard capacity caps for one collision pass.
///
/// Limits prevent runaway allocation or O(n²) blowups on degenerate scenes while keeping truncation
/// deterministic across every target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContactLimits {
    /// Maximum 2D grid cells a single body may span before being skipped and setting
    /// [`CollisionStats::broadphase_limited`].
    pub max_body_cells: u64,
    /// Maximum total `(cell, body)` entries inserted into the broad-phase grid per pass.
    /// Once exhausted, only the indexed prefix is queried, bounding discovery cell visits too.
    pub max_grid_cells: usize,
    /// Maximum unique candidate pairs emitted by the broad phase before truncating and setting
    /// [`CollisionStats::broadphase_limited`].
    pub max_candidate_pairs: usize,
    /// Maximum part-pair separating axes cached per body pair in [`SeparatorMemo`].
    pub max_separators: usize,
    /// Maximum part pairs whose vertex supports are cached per body pair in [`Supports`].
    pub max_support_pairs: usize,
}

impl Default for ContactLimits {
    fn default() -> Self {
        Self {
            max_body_cells: 4096,
            max_grid_cells: 1 << 20,
            max_candidate_pairs: 1 << 20,
            max_separators: DEFAULT_MAX_SEPARATORS,
            max_support_pairs: DEFAULT_MAX_SUPPORT_PAIRS,
        }
    }
}

impl StateHash for ContactLimits {
    fn hash_into(&self, mix: &mut Mix) {
        self.max_body_cells.hash_into(mix);
        (self.max_grid_cells as u64).hash_into(mix);
        (self.max_candidate_pairs as u64).hash_into(mix);
        (self.max_separators as u64).hash_into(mix);
        (self.max_support_pairs as u64).hash_into(mix);
    }
}

impl DetState for ContactLimits {
    const STATE_TAG: [u8; 8] = *b"RGCOLLMT";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u64(self.max_body_cells);
        w.u64(self.max_grid_cells as u64);
        w.u64(self.max_candidate_pairs as u64);
        w.u64(self.max_separators as u64);
        w.u64(self.max_support_pairs as u64);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let max_body_cells = r.u64()?;
        let max_grid_cells = usize::try_from(r.u64()?)
            .map_err(|_| DetStateError::bad_value("contact limits max_grid_cells overflows usize"))?;
        let max_candidate_pairs = usize::try_from(r.u64()?)
            .map_err(|_| DetStateError::bad_value("contact limits max_candidate_pairs overflows usize"))?;
        let max_separators = usize::try_from(r.u64()?)
            .map_err(|_| DetStateError::bad_value("contact limits max_separators overflows usize"))?;
        let max_support_pairs = usize::try_from(r.u64()?)
            .map_err(|_| DetStateError::bad_value("contact limits max_support_pairs overflows usize"))?;
        Ok(Self {
            max_body_cells,
            max_grid_cells,
            max_candidate_pairs,
            max_separators,
            max_support_pairs,
        })
    }
}

/// Caller-supplied parameters for the collision geometry and contact pass.
///
/// [`Default`] provides neutral engine defaults (`cell = 8.0` m, `separator_cache = true`,
/// `edge_axes = true`, `up = Vec3::Y`, `collided_speed2 = 0.0`, `sphere_face_slack = 0.0`). Callers that require specific
/// tuning values pass their own [`ContactParams`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactParams {
    /// Broad-phase grid cell edge length in meters.
    pub cell: f32,
    /// Enable per-pair separating-axis caching in [`SeparatorMemo`].
    pub separator_cache: bool,
    /// Enable edge-edge cross-product separating axes in SAT (`false` tests face normals only).
    pub edge_axes: bool,
    /// World up direction used for horizontal tie-break directions (`STACK_DIRS`) and the 2D
    /// broad-phase grid plane.
    pub up: Vec3,
    /// Minimum squared relative speed (m²/s²) for a contact to be reported as an impact (`0.0`
    /// reports all contacts).
    pub collided_speed2: f32,
    /// Hard capacity limits for grid cells, candidate pairs, and SAT caches.
    pub limits: ContactLimits,
    /// Optional relative face-foot tolerance for sphere-part queries; `0.0` uses exact feature
    /// classification. A positive finite scale computes `scale * (1.0 + part.radius)` before
    /// comparing every face projection against `offset + slack`. Nonpositive or non-finite
    /// scales use the exact path. See [`pair::sphere_part_with_face_slack`].
    pub sphere_face_slack: f32,
}

impl Default for ContactParams {
    fn default() -> Self {
        Self {
            cell: DEFAULT_CELL_SIZE,
            separator_cache: true,
            edge_axes: true,
            up: Vec3::Y,
            collided_speed2: 0.0,
            limits: ContactLimits::default(),
            sphere_face_slack: 0.0,
        }
    }
}

impl StateHash for ContactParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.cell.hash_into(mix);
        self.separator_cache.hash_into(mix);
        self.edge_axes.hash_into(mix);
        self.up.hash_into(mix);
        self.collided_speed2.hash_into(mix);
        self.limits.hash_into(mix);
        self.sphere_face_slack.hash_into(mix);
    }
}

impl DetState for ContactParams {
    const STATE_TAG: [u8; 8] = *b"RGCOLPRM";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        self.save_v1_fields(w);
        w.f32(self.sphere_face_slack);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let mut params = Self::load_v1_fields(r)?;
        params.sphere_face_slack = r.f32()?;
        Ok(params)
    }
}

impl ContactParams {
    fn save_v1_fields(&self, w: &mut DetWriter) {
        w.f32(self.cell);
        w.bool(self.separator_cache);
        w.bool(self.edge_axes);
        self.up.save(w);
        w.f32(self.collided_speed2);
        self.limits.save(w);
    }

    fn load_v1_fields(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            cell: r.f32()?,
            separator_cache: r.bool()?,
            edge_axes: r.bool()?,
            up: Vec3::load(r)?,
            collided_speed2: r.f32()?,
            limits: ContactLimits::load(r)?,
            sphere_face_slack: 0.0,
        })
    }
}

struct ContactParamsV1(ContactParams);

impl DetState for ContactParamsV1 {
    const STATE_TAG: [u8; 8] = ContactParams::STATE_TAG;
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.0.save_v1_fields(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let mut params = ContactParams::load_v1_fields(r)?;
        params.sphere_face_slack = 1e-4;
        Ok(Self(params))
    }
}

/// Upgrade a standalone version-1 [`ContactParams`] snapshot to version 2.
///
/// Preserves the tick and every stored field, making the former implicit sphere-face tolerance
/// explicit as `sphere_face_slack = 1e-4`. Valid version-2 frames are returned byte for byte.
/// Composite caller-owned state must migrate its own outer layout separately.
///
/// # Errors
///
/// Returns [`DetStateError`] for damaged frames, other tags, or unsupported versions.
pub fn upgrade_contact_params_snapshot(bytes: &[u8]) -> Result<Vec<u8>, DetStateError> {
    match crate::state::restore::<ContactParams>(bytes) {
        Ok(_) => Ok(bytes.to_vec()),
        Err(DetStateError::BadVersion {
            found: 1,
            expected: 2,
        }) => {
            let (tick, ContactParamsV1(params)) = crate::state::restore::<ContactParamsV1>(bytes)?;
            crate::state::snapshot(&params, tick)
        }
        Err(error) => Err(error),
    }
}

/// Diagnostics and work counters produced by a collision pass (never hashed or snapshotted).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CollisionStats {
    /// Bodies that took part in the pass.
    pub bodies: usize,
    /// Candidate pairs emitted by the broad phase.
    pub pairs: usize,
    /// Pairs found touching.
    pub contacts: usize,
    /// Deepest overlap observed, in meters (`0.0` if none).
    pub max_depth: f32,
    /// Position-memoized narrow-phase queries requested.
    pub narrow_tests: usize,
    /// Narrow-phase queries answered from [`OverlapMemo`] because both positions were bit-identical.
    pub narrow_reused: usize,
    /// Separating-axis evaluations performed by discrete convex-part SAT checks.
    pub axis_tests: usize,
    /// Checks rejected on the first test by a cached separating axis in [`SeparatorMemo`].
    pub axis_reused: usize,
    /// Multi-part hull volumes requested from [`GeomPool`].
    pub hulls: usize,
    /// Hull volumes reused from the previous tick with bit-identical orientation.
    pub hulls_kept: usize,
    /// Set when the broad phase rejects invalid bounds, skips a body exceeding
    /// [`ContactLimits::max_body_cells`], or hits [`ContactLimits::max_grid_cells`] or
    /// [`ContactLimits::max_candidate_pairs`].
    pub broadphase_limited: bool,
}

/// Physics state of one body entering the collision pipeline, parameterized by an arbitrary
/// caller-owned payload `U`.
#[derive(Clone, Debug, PartialEq)]
pub struct CollideBody<U> {
    /// Generational entity handle (used to key cross-tick hull reuse in [`GeomPool`]).
    pub id: EntityId,
    /// Current world-space position.
    pub position: Vec3,
    /// World-space position at the start of the tick, prior to motion (for swept queries).
    pub start: Vec3,
    /// Linear velocity in m/s.
    pub velocity: Vec3,
    /// World-space orientation basis (`right`, `up`, `front`).
    pub rotation: Basis3,
    /// Local collision shape.
    pub shape: ColliderShape,
    /// Mass in kg.
    pub mass: f32,
    /// Inverse mass (`0.0` for fixed bodies).
    pub inv_mass: f32,
    /// Whether this body moves; pairs of two non-moving bodies are never tested.
    pub moving: bool,
    /// Cached world-space AABB minimum corner `[x, y, z]` (kept current via [`Self::update_bounds`]).
    pub lo: [f32; 3],
    /// Cached world-space AABB maximum corner `[x, y, z]` (kept current via [`Self::update_bounds`]).
    pub hi: [f32; 3],
    /// Caller-owned payload (game tags, team, movement flags, etc.).
    pub user: U,
}

impl<U> CollideBody<U> {
    /// Construct a [`CollideBody`] at `position` with `rotation`, `shape`, `mass`, `moving`, and
    /// `user`, initializing `start = position`, `velocity = Vec3::ZERO`, `inv_mass` from `moving`
    /// and `mass`, and computing `(lo, hi)` via [`bounds_of`].
    #[must_use]
    pub fn new(
        id: EntityId,
        position: Vec3,
        rotation: Basis3,
        shape: ColliderShape,
        mass: f32,
        moving: bool,
        user: U,
    ) -> Self {
        let inv_mass = if moving && mass > 0.0 && mass.is_finite() {
            1.0 / mass
        } else {
            0.0
        };
        let (lo, hi) = bounds_of(position, &rotation, shape);
        Self {
            id,
            position,
            start: position,
            velocity: Vec3::ZERO,
            rotation,
            shape,
            mass,
            inv_mass,
            moving,
            lo,
            hi,
            user,
        }
    }

    /// Recompute [`Self::lo`] and [`Self::hi`] from the current pose and shape.
    pub fn update_bounds(&mut self) {
        let (lo, hi) = bounds_of(self.position, &self.rotation, self.shape);
        self.lo = lo;
        self.hi = hi;
    }
}

fn hash_basis(b: &Basis3, mix: &mut Mix) {
    b.right.hash_into(mix);
    b.up.hash_into(mix);
    b.front.hash_into(mix);
}

fn hash_shape(s: &ColliderShape, mix: &mut Mix) {
    match *s {
        ColliderShape::None => 0u8.hash_into(mix),
        ColliderShape::Sphere { radius } => {
            1u8.hash_into(mix);
            radius.hash_into(mix);
        }
        ColliderShape::Box { centre, half } => {
            2u8.hash_into(mix);
            centre.hash_into(mix);
            half.hash_into(mix);
        }
        ColliderShape::Hull { centre, radius, wall } => {
            3u8.hash_into(mix);
            centre.hash_into(mix);
            radius.hash_into(mix);
            wall.hash_into(mix);
        }
    }
}

fn save_basis(b: &Basis3, w: &mut DetWriter) {
    b.right.save(w);
    b.up.save(w);
    b.front.save(w);
}

fn load_basis(r: &mut DetReader<'_>) -> Result<Basis3, DetStateError> {
    Ok(Basis3 {
        right: Vec3::load(r)?,
        up: Vec3::load(r)?,
        front: Vec3::load(r)?,
    })
}

fn save_shape(s: &ColliderShape, w: &mut DetWriter) {
    match *s {
        ColliderShape::None => w.u8(0),
        ColliderShape::Sphere { radius } => {
            w.u8(1);
            w.f32(radius);
        }
        ColliderShape::Box { centre, half } => {
            w.u8(2);
            for v in centre.into_iter().chain(half) {
                w.f32(v);
            }
        }
        ColliderShape::Hull { centre, radius, wall } => {
            w.u8(3);
            for v in centre.into_iter().chain([radius, wall]) {
                w.f32(v);
            }
        }
    }
}

fn load_shape(r: &mut DetReader<'_>) -> Result<ColliderShape, DetStateError> {
    match r.u8()? {
        0 => Ok(ColliderShape::None),
        1 => Ok(ColliderShape::Sphere { radius: r.f32()? }),
        2 => Ok(ColliderShape::Box {
            centre: [r.f32()?, r.f32()?, r.f32()?],
            half: [r.f32()?, r.f32()?, r.f32()?],
        }),
        3 => Ok(ColliderShape::Hull {
            centre: [r.f32()?, r.f32()?, r.f32()?],
            radius: r.f32()?,
            wall: r.f32()?,
        }),
        _ => Err(DetStateError::bad_value("unknown collider shape tag")),
    }
}

impl<U: StateHash> StateHash for CollideBody<U> {
    fn hash_into(&self, mix: &mut Mix) {
        self.id.index.hash_into(mix);
        self.id.generation.hash_into(mix);
        self.position.hash_into(mix);
        self.start.hash_into(mix);
        self.velocity.hash_into(mix);
        hash_basis(&self.rotation, mix);
        hash_shape(&self.shape, mix);
        self.mass.hash_into(mix);
        self.inv_mass.hash_into(mix);
        self.moving.hash_into(mix);
        self.user.hash_into(mix);
    }
}

impl<U: Serialize + DeserializeOwned> DetState for CollideBody<U> {
    const STATE_TAG: [u8; 8] = *b"RGCOLBDY";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.id.index);
        w.u32(self.id.generation);
        self.position.save(w);
        self.start.save(w);
        self.velocity.save(w);
        save_basis(&self.rotation, w);
        save_shape(&self.shape, w);
        w.f32(self.mass);
        w.f32(self.inv_mass);
        w.bool(self.moving);
        w.put(&self.user);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let id = EntityId {
            index: r.u32()?,
            generation: r.u32()?,
        };
        let position = Vec3::load(r)?;
        let start = Vec3::load(r)?;
        let velocity = Vec3::load(r)?;
        let rotation = load_basis(r)?;
        let shape = load_shape(r)?;
        let mass = r.f32()?;
        let inv_mass = r.f32()?;
        let moving = r.bool()?;
        let user = r.take()?;
        let (lo, hi) = bounds_of(position, &rotation, shape);
        Ok(Self {
            id,
            position,
            start,
            velocity,
            rotation,
            shape,
            mass,
            inv_mass,
            moving,
            lo,
            hi,
            user,
        })
    }
}
