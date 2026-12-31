// SPDX-License-Identifier: MPL-2.0
//! Unified deterministic world queries over static geometry and bodies (spec 142 § 5, ADR-14315).
//!
//! [`UnifiedQueryWorld`] merges hits from any [`StaticQueryBackend`] (D2 shapes, meshes, height
//! fields, compounds, [`TriangleSource`] stores) and any [`BodyQueryBackend`] (bodies from the
//! solver world or broadphase-tree query backend) into one deterministic, totally ordered hit list.
//!
//! # Canonical hit order
//!
//! Every hit list returned by [`UnifiedQueryWorld`] (`ray_cast_all`, `shape_cast_all`,
//! `overlap_all`, `closest_point_all`) and every single-hit convenience method (`ray_cast_first`,
//! `shape_cast_first`, `closest_point_first`) orders hits by [`QueryHit::cmp_order`]:
//!
//! 1. **Fraction (or distance)** ascending via [`crate::float::det_cmp`]: `-0.0` and `+0.0` compare
//!    equal, finite numbers order by `<`, and any `NaN` sorts last canonically. For ray and shape
//!    casts this is the normalized hit fraction in `[0, max_fraction]`; for overlaps it is `0.0`;
//!    for closest-point queries it is the Euclidean distance in meters.
//! 2. **Source kind**: [`HitSource::Static`] strictly precedes [`HitSource::Body`].
//! 3. **Stable object id** (`stable_id: u64`) ascending.
//! 4. **Compound mesh child** (`child_id: u32`) ascending ([`NO_CHILD_ID`] when the hit is not on
//!    a mesh child of a compound).
//! 5. **Feature or triangle id** (`feature_id: u32`) ascending (`0..` for triangle indices, hull
//!    face indices, or convex compound child indices; [`NO_FEATURE_ID`] when none applies).
//! 6. **Querying compound child** (`query_child_id: u32`) ascending ([`NO_CHILD_ID`] unless the
//!    query shape is a compound split into per-child queries).
//!
//! Distinct hits from one query differ in at least one of these keys provided every static object
//! and body carries a unique `stable_id` ([`StaticScene::try_push_shape_with_layer`] and
//! [`StaticScene::try_push_triangle_source_with`] reject duplicates). The order is therefore a
//! strict total order on `(canonical(fraction), source, stable_id, child_id, feature_id,
//! query_child_id)`, and coplanar static surfaces, mesh children of one compound meeting at an
//! edge, and bodies resting directly on static terrain always resolve identically across x86-64,
//! aarch64, `Mode::Strict`, `Mode::Fast`, and any worker count.
//!
//! # Purity
//!
//! Every query method takes `&self`, writes only to caller-owned buffers or newly returned `Vec`s,
//! mutates no saved world state, and yields identical results in [`Mode::Strict`] and
//! [`Mode::Fast`] at any concurrency level.

use super::contacts::{
    ContactManifold, ContactQuery, ContactQueryError, ContactScratch, PlacedShape, append_shape_contacts,
    visit_triangle_contacts,
};
use core::cmp::Ordering;

use crate::body::{BodyType, QueryGeometry};
use crate::capture::{
    CaptureChannels, FilterRecord, QueryHitRecord, QueryKind, QueryRecord, QueryTap, TapRef,
};
use crate::det_math::Mode;
use crate::float::{canonical, det_clamp, det_cmp, det_min};
use crate::geom::compound::CompoundChild;
use crate::geom::shape::Shape;
use crate::geom::tri_source::{TriangleSource, test_bounds_overlap};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, TINY_SQ, Transform, Vec3, sqrt};
use crate::narrow::distance::{
    DistanceInput, ShapeCastPairInput, ShapeProxy, SimplexCache, shape_cast as gjk_shape_cast, shape_distance,
};
use crate::narrow::hull::{Capsule, Hull, Sphere, transform_aabb};
use crate::narrow::triangle::closest_point_on_triangle;
use crate::narrow::vec_math::{
    Plane, inv_mul_transforms, inv_rotate_vector, inv_transform_point, invert_transform, mul_transforms,
    rotate_vector, transform_point,
};
use crate::query::floor::FloorMotion;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::world::World;

/// Sentinel [`QueryHit::feature_id`] when no sub-feature or triangle index applies.
pub const NO_FEATURE_ID: u32 = u32::MAX;

/// Sentinel [`QueryHit::child_id`] and [`QueryHit::query_child_id`] when no compound child applies.
pub const NO_CHILD_ID: u32 = u32::MAX;

/// Word mixed before the compound child keys in [`QueryHit`]'s state hash, so a hit with either key
/// set never hashes like a hit with neither.
const CHILD_KEY_MARK: u64 = u64::from_le_bytes(*b"qhitchld");

/// Small AABB inflation for coplanar ray-triangle queries, meters.
pub(crate) const RAY_AABB_PAD: f32 = 1.0e-5;

/// Whether a [`QueryHit`] came from static world geometry or from a body.
///
/// In [`QueryHit::cmp_order`], [`HitSource::Static`] always precedes [`HitSource::Body`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HitSource {
    /// Static world geometry (terrain, height field, static mesh, static shape or triangle source).
    Static = 0,
    /// A body from the body query backend.
    Body = 1,
}

impl StateHash for HitSource {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(*self as u64);
    }
}

impl DetState for HitSource {
    const STATE_TAG: [u8; 8] = *b"qhitsrc\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(*self as u8);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(HitSource::Static),
            1 => Ok(HitSource::Body),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid HitSource tag {v}"),
            }),
        }
    }
}

/// One unified query hit from a ray cast, shape cast, overlap or closest-point query.
///
/// Ordered canonically by [`QueryHit::cmp_order`]:
/// `(det_cmp(fraction), source, stable_id, child_id, feature_id, query_child_id)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QueryHit {
    /// Hit fraction in `[0, max_fraction]` for ray/shape casts, `0.0` for overlaps, or Euclidean
    /// distance in meters for closest-point queries. Always canonicalized (`+0.0`, canonical NaN).
    pub fraction: f32,
    /// World-space contact, intersection or closest point.
    pub point: Vec3,
    /// World-space outward unit surface normal (zero when undefined, e.g. initial overlap).
    pub normal: Vec3,
    /// Static geometry (`Static`) or body (`Body`).
    pub source: HitSource,
    /// Stable identifier of the hit static object or body.
    pub stable_id: u64,
    /// Sub-feature or triangle identifier within the hit object (e.g. triangle id, hull face
    /// index, or [`NO_FEATURE_ID`]). On a compound target it is the child index for a convex child
    /// (one hit per child), and the child's own triangle id for a mesh child (see
    /// [`QueryHit::child_id`]).
    pub feature_id: u32,
    /// Index of the compound mesh child whose triangle [`QueryHit::feature_id`] names, or
    /// [`NO_CHILD_ID`]. Two mesh children of one compound can share local triangle ids; this key
    /// keeps their hits distinct.
    pub child_id: u32,
    /// Index of the child of a compound query shape that produced this hit, or [`NO_CHILD_ID`] when
    /// the query shape is not a compound. A compound query shape is split into one query per child,
    /// and two children can touch the same target feature.
    pub query_child_id: u32,
    /// Surface material index (`0` when unspecified).
    pub material: u16,
    /// True when the query started already overlapping the target (`fraction == 0.0`).
    pub started_overlapping: bool,
}

impl QueryHit {
    /// Canonical total order over unified query hits:
    ///
    /// 1. `fraction` ascending via [`crate::float::det_cmp`] (`-0.0 == +0.0`, canonical NaN last);
    /// 2. `source`: [`HitSource::Static`] before [`HitSource::Body`];
    /// 3. `stable_id` ascending;
    /// 4. `child_id` ascending;
    /// 5. `feature_id` ascending;
    /// 6. `query_child_id` ascending.
    #[inline]
    #[must_use]
    pub fn cmp_order(&self, other: &Self) -> Ordering {
        det_cmp(self.fraction, other.fraction)
            .then_with(|| self.source.cmp(&other.source))
            .then_with(|| self.stable_id.cmp(&other.stable_id))
            .then_with(|| self.child_id.cmp(&other.child_id))
            .then_with(|| self.feature_id.cmp(&other.feature_id))
            .then_with(|| self.query_child_id.cmp(&other.query_child_id))
    }

    #[inline]
    fn canonicalize(mut self) -> Self {
        self.fraction = canonical(self.fraction);
        self.point = Vec3::new(
            canonical(self.point.x),
            canonical(self.point.y),
            canonical(self.point.z),
        );
        self.normal = Vec3::new(
            canonical(self.normal.x),
            canonical(self.normal.y),
            canonical(self.normal.z),
        );
        self
    }
}

impl StateHash for QueryHit {
    fn hash_into(&self, mix: &mut Mix) {
        mix.f32(self.fraction);
        self.point.hash_into(mix);
        self.normal.hash_into(mix);
        self.source.hash_into(mix);
        mix.u64(self.stable_id);
        mix.u64(u64::from(self.feature_id));
        mix.u64(u64::from(self.material));
        self.started_overlapping.hash_into(mix);
        // The child keys are mixed only when set: a hit outside any compound split hashes exactly as
        // the version-1 record did.
        if self.child_id != NO_CHILD_ID || self.query_child_id != NO_CHILD_ID {
            mix.u64(CHILD_KEY_MARK);
            mix.u64(u64::from(self.child_id));
            mix.u64(u64::from(self.query_child_id));
        }
    }
}

impl DetState for QueryHit {
    const STATE_TAG: [u8; 8] = *b"qhitrec\0";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.fraction);
        self.point.save(w);
        self.normal.save(w);
        self.source.save(w);
        w.u64(self.stable_id);
        w.u32(self.feature_id);
        w.u32(self.child_id);
        w.u32(self.query_child_id);
        w.u16(self.material);
        w.bool(self.started_overlapping);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            fraction: r.f32()?,
            point: Vec3::load(r)?,
            normal: Vec3::load(r)?,
            source: HitSource::load(r)?,
            stable_id: r.u64()?,
            feature_id: r.u32()?,
            child_id: r.u32()?,
            query_child_id: r.u32()?,
            material: r.u16()?,
            started_overlapping: r.bool()?,
        })
    }
}

/// Sort `hits` in place into [`QueryHit::cmp_order`].
#[inline]
pub fn sort_hits(hits: &mut [QueryHit]) {
    hits.sort_by(QueryHit::cmp_order);
}

/// Which [`BodyType`] values pass a [`QueryFilter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BodyTypeMask {
    /// Include [`BodyType::Static`] bodies.
    pub static_bodies: bool,
    /// Include [`BodyType::Dynamic`] bodies.
    pub dynamic_bodies: bool,
    /// Include [`BodyType::Kinematic`] bodies.
    pub kinematic_bodies: bool,
}

impl BodyTypeMask {
    /// Include static, dynamic and kinematic bodies.
    pub const ALL: Self = Self {
        static_bodies: true,
        dynamic_bodies: true,
        kinematic_bodies: true,
    };

    /// Include only dynamic bodies.
    pub const DYNAMIC_ONLY: Self = Self {
        static_bodies: false,
        dynamic_bodies: true,
        kinematic_bodies: false,
    };

    /// Include dynamic and kinematic bodies (excluding static bodies).
    pub const NON_STATIC: Self = Self {
        static_bodies: false,
        dynamic_bodies: true,
        kinematic_bodies: true,
    };

    /// True if `body_type` is enabled by this mask.
    #[inline]
    #[must_use]
    pub const fn matches(self, body_type: BodyType) -> bool {
        match body_type {
            BodyType::Static => self.static_bodies,
            BodyType::Dynamic => self.dynamic_bodies,
            BodyType::Kinematic => self.kinematic_bodies,
        }
    }
}

impl Default for BodyTypeMask {
    #[inline]
    fn default() -> Self {
        Self::ALL
    }
}

impl StateHash for BodyTypeMask {
    fn hash_into(&self, mix: &mut Mix) {
        self.static_bodies.hash_into(mix);
        self.dynamic_bodies.hash_into(mix);
        self.kinematic_bodies.hash_into(mix);
    }
}

impl DetState for BodyTypeMask {
    const STATE_TAG: [u8; 8] = *b"qbtmask\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.bool(self.static_bodies);
        w.bool(self.dynamic_bodies);
        w.bool(self.kinematic_bodies);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            static_bodies: r.bool()?,
            dynamic_bodies: r.bool()?,
            kinematic_bodies: r.bool()?,
        })
    }
}

/// Optional caller predicate receiving `(source, stable_id, layer_mask)`.
#[derive(Clone, Copy)]
pub struct QueryFilterHook(pub fn(HitSource, u64, u32) -> bool);

impl core::fmt::Debug for QueryFilterHook {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("QueryFilterHook(..)")
    }
}

impl PartialEq for QueryFilterHook {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl Eq for QueryFilterHook {}

/// Filter controlling which static geometry and bodies participate in a unified query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryFilter {
    /// Include static world geometry.
    pub include_statics: bool,
    /// Include bodies from the body backend.
    pub include_bodies: bool,
    /// Allowed body types when `include_bodies` is true.
    pub body_types: BodyTypeMask,
    /// Layer bitmask (`(entry_layers & layer_mask) != 0` must hold).
    pub layer_mask: u32,
    /// Optional stable id of one static entry to ignore.
    pub exclude_static: Option<u64>,
    /// Optional stable id of one body to ignore (e.g. self-exclusion).
    pub exclude_body: Option<u64>,
    /// Optional escape-hatch predicate.
    pub custom: Option<QueryFilterHook>,
    /// Which geometry bodies are tested with. Under [`QueryGeometry::Complex`] a body with query
    /// geometry is culled by the union of its simple and complex boxes and tested against the complex
    /// geometry; a body without it, and every static entry, answers with its simple geometry.
    pub geometry: QueryGeometry,
}

impl QueryFilter {
    /// Match all static geometry and all bodies across all layers, with simple geometry.
    pub const ALL: Self = Self {
        include_statics: true,
        include_bodies: true,
        body_types: BodyTypeMask::ALL,
        layer_mask: u32::MAX,
        exclude_static: None,
        exclude_body: None,
        custom: None,
        geometry: QueryGeometry::Simple,
    };

    /// Match static geometry only.
    pub const STATICS_ONLY: Self = Self {
        include_bodies: false,
        ..Self::ALL
    };

    /// Match bodies only.
    pub const BODIES_ONLY: Self = Self {
        include_statics: false,
        ..Self::ALL
    };

    /// Whether a static object with `(stable_id, layer_bits)` passes this filter.
    #[inline]
    #[must_use]
    pub fn accepts_static(&self, stable_id: u64, layer_bits: u32) -> bool {
        if !self.include_statics {
            return false;
        }
        if self.exclude_static == Some(stable_id) {
            return false;
        }
        if (layer_bits & self.layer_mask) == 0 {
            return false;
        }
        if let Some(hook) = self.custom
            && !(hook.0)(HitSource::Static, stable_id, layer_bits)
        {
            return false;
        }
        true
    }

    /// Whether a body with `(stable_id, body_type, layer_bits)` passes this filter.
    #[inline]
    #[must_use]
    pub fn accepts_body(&self, stable_id: u64, body_type: BodyType, layer_bits: u32) -> bool {
        if !self.include_bodies || !self.body_types.matches(body_type) {
            return false;
        }
        if self.exclude_body == Some(stable_id) {
            return false;
        }
        if (layer_bits & self.layer_mask) == 0 {
            return false;
        }
        if let Some(hook) = self.custom
            && !(hook.0)(HitSource::Body, stable_id, layer_bits)
        {
            return false;
        }
        true
    }
}

impl Default for QueryFilter {
    #[inline]
    fn default() -> Self {
        Self::ALL
    }
}

/// Input ray segment `origin + t * translation` for `t` in `[0, max_fraction]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayInput {
    /// World-space ray start point, meters.
    pub origin: Vec3,
    /// World-space ray displacement vector, meters.
    pub translation: Vec3,
    /// Upper bound on hit fraction `t` (typically `1.0`). Must be finite and `>= 0.0`.
    pub max_fraction: f32,
}

impl RayInput {
    /// Segment from `from` to `to` (`max_fraction = 1.0`).
    #[inline]
    #[must_use]
    pub fn segment(from: Vec3, to: Vec3) -> Self {
        Self {
            origin: from,
            translation: to - from,
            max_fraction: 1.0,
        }
    }

    /// Ray starting at `origin` along normalized `direction` for `range` meters (`max_fraction = 1.0`).
    ///
    /// Returns `None` when inputs are non-finite, `range <= 0.0`, or `direction` is near zero.
    #[must_use]
    pub fn from_dir_range(origin: Vec3, direction: Vec3, range: f32) -> Option<Self> {
        if !origin.is_finite() || !direction.is_finite() || !(range.is_finite() && range > 0.0) {
            return None;
        }
        let len2 = direction.length_squared();
        if !(len2.is_finite() && len2 > TINY_SQ) {
            return None;
        }
        let unit = direction.scale(1.0 / sqrt(len2));
        let translation = unit.scale(range);
        if !translation.is_finite() {
            return None;
        }
        Some(Self {
            origin,
            translation,
            max_fraction: 1.0,
        })
    }

    /// Whether every coordinate and `max_fraction >= 0.0` is finite.
    #[inline]
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.origin.is_finite()
            && self.translation.is_finite()
            && self.max_fraction.is_finite()
            && self.max_fraction >= 0.0
    }

    /// World-space AABB enclosing `origin..=origin + max_fraction * translation`.
    #[inline]
    #[must_use]
    pub fn aabb(&self) -> Aabb {
        let end = self.origin + self.translation.scale(self.max_fraction);
        Aabb {
            lower: self.origin.min(end),
            upper: self.origin.max(end),
        }
    }
}

/// Linear cast of `shape` starting at `transform` along `translation` over `[0, max_fraction]`.
#[derive(Clone, Copy, Debug)]
pub struct ShapeCastInput<'a> {
    /// Moving shape (`Sphere`, `Capsule`, `Hull`, or `Compound` of convex children).
    pub shape: &'a Shape,
    /// Starting world-space transform of `shape`.
    pub transform: Transform,
    /// World-space linear translation vector, meters.
    pub translation: Vec3,
    /// Upper bound on hit fraction `t` (typically `1.0`). Must be finite and `>= 0.0`.
    pub max_fraction: f32,
}

impl<'a> ShapeCastInput<'a> {
    /// Whether the transform, translation and `max_fraction` are finite and valid.
    #[inline]
    #[must_use]
    pub fn is_valid(&self) -> bool {
        transform_is_finite(self.transform)
            && self.translation.is_finite()
            && self.max_fraction.is_finite()
            && self.max_fraction >= 0.0
            && self.shape.is_valid()
    }

    /// Swept world-space AABB over `[0, max_fraction]`.
    #[inline]
    #[must_use]
    pub fn swept_aabb(&self) -> Aabb {
        let start = self.shape.compute_aabb(self.transform);
        let delta = self.translation.scale(self.max_fraction);
        let end = Aabb {
            lower: start.lower + delta,
            upper: start.upper + delta,
        };
        Aabb {
            lower: start.lower.min(end.lower),
            upper: start.upper.max(end.upper),
        }
    }
}

/// Instantaneous overlap query of `shape` placed at `transform`.
#[derive(Clone, Copy, Debug)]
pub struct OverlapQuery<'a> {
    /// Query shape (`Sphere`, `Capsule`, `Hull`, or `Compound`).
    pub shape: &'a Shape,
    /// World-space transform of `shape`.
    pub transform: Transform,
}

impl<'a> OverlapQuery<'a> {
    /// Whether the transform and shape are finite and valid.
    #[inline]
    #[must_use]
    pub fn is_valid(&self) -> bool {
        transform_is_finite(self.transform) && self.shape.is_valid()
    }

    /// World-space AABB of the query shape.
    #[inline]
    #[must_use]
    pub fn aabb(&self) -> Aabb {
        self.shape.compute_aabb(self.transform)
    }
}

/// Closest-point query around `point` within `max_distance` meters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClosestPointInput {
    /// World-space query point, meters.
    pub point: Vec3,
    /// Maximum Euclidean distance to report, meters (inclusive; `f32::INFINITY` for unbounded).
    pub max_distance: f32,
}

impl ClosestPointInput {
    /// Whether `point` is finite and `max_distance` is non-negative and not NaN.
    #[inline]
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.point.is_finite() && !self.max_distance.is_nan() && self.max_distance >= 0.0
    }
}

/// Read-only body query backend consumed by [`UnifiedQueryWorld`] and
/// [`crate::query::layered::LayeredGround`].
///
/// Owed: adapter over the broadphase-tree query module in integration 2.
///
/// Implementations must take `&self`, mutate no saved state, and emit hits with
/// `source == HitSource::Body` and stable body ids. [`UnifiedQueryWorld`] sorts the merged output
/// into [`QueryHit::cmp_order`].
pub trait BodyQueryBackend: Sync {
    /// Appends geometric contacts. Custom backends override this to support contact batches.
    ///
    /// # Errors
    /// Returns `Unsupported` unless the backend implements this operation.
    fn overlap_contacts(
        &self,
        query: &ContactQuery<'_>,
        mode: Mode,
        out: &mut Vec<ContactManifold>,
        scratch: &mut ContactScratch,
    ) -> Result<(), ContactQueryError> {
        let _ = (query, mode, out, scratch);
        Err(ContactQueryError::Unsupported)
    }

    /// Append all ray hits against bodies passing `filter` into `out`.
    fn ray_cast(&self, ray: RayInput, filter: &QueryFilter, mode: Mode, out: &mut Vec<QueryHit>);

    /// Append all shape-cast hits against bodies passing `filter` into `out`.
    fn shape_cast(
        &self,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        mode: Mode,
        out: &mut Vec<QueryHit>,
    );

    /// Append all overlapping bodies passing `filter` into `out` (`fraction = 0.0`).
    fn overlap(&self, query: &OverlapQuery<'_>, filter: &QueryFilter, mode: Mode, out: &mut Vec<QueryHit>);

    /// Append all closest points within `input.max_distance` against bodies passing `filter` into
    /// `out` (`fraction` = Euclidean distance in meters).
    fn closest_point(
        &self,
        input: ClosestPointInput,
        filter: &QueryFilter,
        mode: Mode,
        out: &mut Vec<QueryHit>,
    );

    /// Lowest bound of the bodies passing `filter` whose world bounds contain the vertical line
    /// through `xz`.
    ///
    /// An unbounded downward floor search (`search_below == f32::INFINITY`) sizes its body probe
    /// from this value, so a backend that reports it is searched to its deepest candidate. The
    /// default returns [`BodyColumnExtent::Unreported`], which limits that search to
    /// [`UNREPORTED_BODY_PROBE_DEPTH_M`]; every backend in this module reports the exact bound.
    fn column_extent(&self, xz: [f32; 2], filter: &QueryFilter) -> BodyColumnExtent {
        let _ = (xz, filter);
        BodyColumnExtent::Unreported
    }

    /// The capture tap queries through this backend report to (spec 15 "Capture hook"). The
    /// default has none.
    fn capture_tap(&self) -> Option<&dyn QueryTap> {
        None
    }

    /// Centre-of-mass linear velocity and host tag of body `stable_id` when that body is a floor.
    ///
    /// The default is zero velocity and untagged ground. Hover rise reads `linear[1]` only. A
    /// rotating platform's rim speed is not derived here; a host that needs it overrides this
    /// method. The engine does not read `user_data` for the tag.
    fn floor_motion(&self, stable_id: u64) -> FloorMotion {
        let _ = stable_id;
        FloorMotion::stationary()
    }
}

/// Answer of [`BodyQueryBackend::column_extent`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BodyColumnExtent {
    /// The backend does not report column bounds; unbounded floor searches probe bodies down to
    /// [`UNREPORTED_BODY_PROBE_DEPTH_M`].
    Unreported,
    /// No body passing the filter has bounds containing the column.
    Empty,
    /// Lowest world-space `y` of the bounds of any body passing the filter whose bounds contain
    /// the column.
    LowestY(f32),
}

/// Probe depth for an unbounded floor search against a backend that returns
/// [`BodyColumnExtent::Unreported`], or that reports bodies no deeper than this: the body probe
/// ray reaches `min(max_y - UNREPORTED_BODY_PROBE_DEPTH_M, -UNREPORTED_BODY_PROBE_DEPTH_M)`.
pub const UNREPORTED_BODY_PROBE_DEPTH_M: f32 = 10_000.0;

/// Whether the xz projection of `aabb`, padded like a ray's bounds, contains `xz`.
#[inline]
fn aabb_contains_column(aabb: Aabb, xz: [f32; 2]) -> bool {
    xz[0] >= aabb.lower.x - RAY_AABB_PAD
        && xz[0] <= aabb.upper.x + RAY_AABB_PAD
        && xz[1] >= aabb.lower.z - RAY_AABB_PAD
        && xz[1] <= aabb.upper.z + RAY_AABB_PAD
}

/// Fold one body's bounds into a running [`BodyColumnExtent`].
#[inline]
pub(crate) fn fold_column_extent(acc: BodyColumnExtent, aabb: Aabb, xz: [f32; 2]) -> BodyColumnExtent {
    if !aabb_contains_column(aabb, xz) {
        return acc;
    }
    match acc {
        BodyColumnExtent::LowestY(y) => BodyColumnExtent::LowestY(det_min(y, aabb.lower.y)),
        _ => BodyColumnExtent::LowestY(aabb.lower.y),
    }
}

/// Read-only static geometry query backend consumed by [`UnifiedQueryWorld`].
///
/// Implementations must take `&self`, mutate no saved state, and emit hits with
/// `source == HitSource::Static` and stable static ids.
pub trait StaticQueryBackend: Sync {
    /// Appends geometric contacts. Custom backends override this to support contact batches.
    ///
    /// # Errors
    /// Returns `Unsupported` unless the backend implements this operation.
    fn overlap_contacts(
        &self,
        query: &ContactQuery<'_>,
        mode: Mode,
        out: &mut Vec<ContactManifold>,
        scratch: &mut ContactScratch,
    ) -> Result<(), ContactQueryError> {
        let _ = (query, mode, out, scratch);
        Err(ContactQueryError::Unsupported)
    }

    /// Append all ray hits against static geometry passing `filter` into `out`.
    fn ray_cast(&self, ray: RayInput, filter: &QueryFilter, mode: Mode, out: &mut Vec<QueryHit>);

    /// Append all shape-cast hits against static geometry passing `filter` into `out`.
    fn shape_cast(
        &self,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        mode: Mode,
        out: &mut Vec<QueryHit>,
    );

    /// Append all overlapping static entries passing `filter` into `out` (`fraction = 0.0`).
    fn overlap(&self, query: &OverlapQuery<'_>, filter: &QueryFilter, mode: Mode, out: &mut Vec<QueryHit>);

    /// Append all closest points within `input.max_distance` against static entries passing
    /// `filter` into `out` (`fraction` = Euclidean distance in meters).
    fn closest_point(
        &self,
        input: ClosestPointInput,
        filter: &QueryFilter,
        mode: Mode,
        out: &mut Vec<QueryHit>,
    );
}

/// Empty body backend (no bodies).
#[derive(Clone, Copy, Debug, Default)]
pub struct EmptyBodyBackend;

impl BodyQueryBackend for EmptyBodyBackend {
    fn overlap_contacts(
        &self,
        _query: &ContactQuery<'_>,
        _mode: Mode,
        _out: &mut Vec<ContactManifold>,
        _scratch: &mut ContactScratch,
    ) -> Result<(), ContactQueryError> {
        Ok(())
    }

    fn ray_cast(&self, _ray: RayInput, _filter: &QueryFilter, _mode: Mode, _out: &mut Vec<QueryHit>) {}
    fn shape_cast(
        &self,
        _cast: &ShapeCastInput<'_>,
        _filter: &QueryFilter,
        _mode: Mode,
        _out: &mut Vec<QueryHit>,
    ) {
    }
    fn overlap(
        &self,
        _query: &OverlapQuery<'_>,
        _filter: &QueryFilter,
        _mode: Mode,
        _out: &mut Vec<QueryHit>,
    ) {
    }
    fn closest_point(
        &self,
        _input: ClosestPointInput,
        _filter: &QueryFilter,
        _mode: Mode,
        _out: &mut Vec<QueryHit>,
    ) {
    }
    fn column_extent(&self, _xz: [f32; 2], _filter: &QueryFilter) -> BodyColumnExtent {
        BodyColumnExtent::Empty
    }
}

/// Empty static geometry backend (no static shapes or triangle sources).
#[derive(Clone, Copy, Debug, Default)]
pub struct EmptyStaticBackend;

impl StaticQueryBackend for EmptyStaticBackend {
    fn overlap_contacts(
        &self,
        _query: &ContactQuery<'_>,
        _mode: Mode,
        _out: &mut Vec<ContactManifold>,
        _scratch: &mut ContactScratch,
    ) -> Result<(), ContactQueryError> {
        Ok(())
    }

    fn ray_cast(&self, _ray: RayInput, _filter: &QueryFilter, _mode: Mode, _out: &mut Vec<QueryHit>) {}
    fn shape_cast(
        &self,
        _cast: &ShapeCastInput<'_>,
        _filter: &QueryFilter,
        _mode: Mode,
        _out: &mut Vec<QueryHit>,
    ) {
    }
    fn overlap(
        &self,
        _query: &OverlapQuery<'_>,
        _filter: &QueryFilter,
        _mode: Mode,
        _out: &mut Vec<QueryHit>,
    ) {
    }
    fn closest_point(
        &self,
        _input: ClosestPointInput,
        _filter: &QueryFilter,
        _mode: Mode,
        _out: &mut Vec<QueryHit>,
    ) {
    }
}

/// Brute-force all-bodies [`BodyQueryBackend`] over a [`World`].
///
/// Walks `world.bodies` in creation-id order (`0..world.body_count()`), skipping dead bodies.
/// Mutates no saved world state and produces identical results in [`Mode::Strict`] and
/// [`Mode::Fast`].
///
/// Owed: adapter over the broadphase-tree query module in integration 2.
#[derive(Clone, Copy, Debug)]
pub struct BruteForceBodyBackend<'a> {
    world: &'a World,
    layers: Option<&'a [u32]>,
}

impl<'a> BruteForceBodyBackend<'a> {
    /// Wrap `world` with every body on layer mask `u32::MAX`.
    #[inline]
    #[must_use]
    pub fn new(world: &'a World) -> Self {
        Self { world, layers: None }
    }

    /// Attach per-body layer masks indexed by `BodyId::index()` (bodies past the slice default to
    /// `u32::MAX`).
    #[inline]
    #[must_use]
    pub fn with_layers(mut self, layers: &'a [u32]) -> Self {
        self.layers = Some(layers);
        self
    }

    #[inline]
    fn body_layer(&self, idx: usize) -> u32 {
        self.layers.and_then(|l| l.get(idx).copied()).unwrap_or(u32::MAX)
    }
}

impl BodyQueryBackend for BruteForceBodyBackend<'_> {
    fn overlap_contacts(
        &self,
        query: &ContactQuery<'_>,
        _mode: Mode,
        out: &mut Vec<ContactManifold>,
        scratch: &mut ContactScratch,
    ) -> Result<(), ContactQueryError> {
        for (idx, body) in self.world.bodies.iter().enumerate() {
            if !body.alive
                || !query
                    .filter
                    .accepts_body(idx as u64, body.body_type, self.body_layer(idx))
            {
                continue;
            }
            append_shape_contacts(
                query,
                PlacedShape {
                    shape: body.shape.query_shape(query.filter.geometry).0,
                    pose: body.transform,
                },
                HitSource::Body,
                idx as u64,
                scratch,
                out,
            );
        }
        Ok(())
    }

    fn capture_tap(&self) -> Option<&dyn QueryTap> {
        Some(self.world)
    }

    fn ray_cast(&self, ray: RayInput, filter: &QueryFilter, _mode: Mode, out: &mut Vec<QueryHit>) {
        if !ray.is_valid() || !filter.include_bodies {
            return;
        }
        let ray_aabb = inflate_aabb(ray.aabb(), RAY_AABB_PAD);
        for (idx, body) in self.world.bodies.iter().enumerate() {
            if !body.alive {
                continue;
            }
            let id = idx as u64;
            if !filter.accepts_body(id, body.body_type, self.body_layer(idx)) {
                continue;
            }
            let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
            if !test_bounds_overlap(ray_aabb.lower, ray_aabb.upper, body_aabb.lower, body_aabb.upper) {
                continue;
            }
            ray_cast_shape(
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                ray,
                HitSource::Body,
                id,
                out,
            );
        }
    }

    fn shape_cast(
        &self,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        _mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        if !cast.is_valid() || !filter.include_bodies {
            return;
        }
        let swept = cast.swept_aabb();
        for (idx, body) in self.world.bodies.iter().enumerate() {
            if !body.alive {
                continue;
            }
            let id = idx as u64;
            if !filter.accepts_body(id, body.body_type, self.body_layer(idx)) {
                continue;
            }
            let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
            if !test_bounds_overlap(swept.lower, swept.upper, body_aabb.lower, body_aabb.upper) {
                continue;
            }
            shape_cast_shape(
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                cast,
                HitSource::Body,
                id,
                out,
            );
        }
    }

    fn overlap(&self, query: &OverlapQuery<'_>, filter: &QueryFilter, _mode: Mode, out: &mut Vec<QueryHit>) {
        if !query.is_valid() || !filter.include_bodies {
            return;
        }
        let q_aabb = query.aabb();
        for (idx, body) in self.world.bodies.iter().enumerate() {
            if !body.alive {
                continue;
            }
            let id = idx as u64;
            if !filter.accepts_body(id, body.body_type, self.body_layer(idx)) {
                continue;
            }
            let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
            if !test_bounds_overlap(q_aabb.lower, q_aabb.upper, body_aabb.lower, body_aabb.upper) {
                continue;
            }
            overlap_shape(
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                query,
                HitSource::Body,
                id,
                out,
            );
        }
    }

    fn closest_point(
        &self,
        input: ClosestPointInput,
        filter: &QueryFilter,
        _mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        if !input.is_valid() || !filter.include_bodies {
            return;
        }
        for (idx, body) in self.world.bodies.iter().enumerate() {
            if !body.alive {
                continue;
            }
            let id = idx as u64;
            if !filter.accepts_body(id, body.body_type, self.body_layer(idx)) {
                continue;
            }
            if input.max_distance.is_finite() {
                let body_aabb = body.shape.query_aabb(body.transform, filter.geometry);
                if aabb_point_distance_sq(body_aabb, input.point) > input.max_distance * input.max_distance {
                    continue;
                }
            }
            closest_point_shape(
                body.shape.query_shape(filter.geometry).0,
                body.transform,
                input,
                HitSource::Body,
                id,
                out,
            );
        }
    }

    fn column_extent(&self, xz: [f32; 2], filter: &QueryFilter) -> BodyColumnExtent {
        let mut acc = BodyColumnExtent::Empty;
        if !filter.include_bodies {
            return acc;
        }
        for (idx, body) in self.world.bodies.iter().enumerate() {
            if !body.alive
                || !transform_is_finite(body.transform)
                || !filter.accepts_body(idx as u64, body.body_type, self.body_layer(idx))
            {
                continue;
            }
            acc = fold_column_extent(acc, body.shape.query_aabb(body.transform, filter.geometry), xz);
        }
        acc
    }

    fn floor_motion(&self, stable_id: u64) -> FloorMotion {
        let Ok(idx) = usize::try_from(stable_id) else {
            return FloorMotion::stationary();
        };
        let Some(body) = self.world.bodies.get(idx) else {
            return FloorMotion::stationary();
        };
        if !body.alive {
            return FloorMotion::stationary();
        }
        let v = body.linear_velocity;
        FloorMotion::from_linear([v.x, v.y, v.z])
    }
}

/// One placed body record for [`SliceBodyBackend`].
#[derive(Clone, Copy, Debug)]
pub struct BodyEntry<'a> {
    /// Stable body identifier.
    pub stable_id: u64,
    /// Static, dynamic or kinematic body kind.
    pub body_type: BodyType,
    /// Layer bitmask.
    pub layer_mask: u32,
    /// World-space body transform.
    pub transform: Transform,
    /// Body collision shape.
    pub shape: &'a Shape,
}

/// Brute-force [`BodyQueryBackend`] over an explicit slice of [`BodyEntry`] records.
///
/// Useful for callers and tests supplying custom stable ids and layer masks outside [`World`].
///
/// Owed: adapter over the broadphase-tree query module in integration 2.
#[derive(Clone, Copy, Debug)]
pub struct SliceBodyBackend<'a>(pub &'a [BodyEntry<'a>]);

impl BodyQueryBackend for SliceBodyBackend<'_> {
    fn overlap_contacts(
        &self,
        query: &ContactQuery<'_>,
        _mode: Mode,
        out: &mut Vec<ContactManifold>,
        scratch: &mut ContactScratch,
    ) -> Result<(), ContactQueryError> {
        for entry in self.0 {
            if !query
                .filter
                .accepts_body(entry.stable_id, entry.body_type, entry.layer_mask)
            {
                continue;
            }
            append_shape_contacts(
                query,
                PlacedShape {
                    shape: entry.shape,
                    pose: entry.transform,
                },
                HitSource::Body,
                entry.stable_id,
                scratch,
                out,
            );
        }
        Ok(())
    }

    fn ray_cast(&self, ray: RayInput, filter: &QueryFilter, _mode: Mode, out: &mut Vec<QueryHit>) {
        if !ray.is_valid() || !filter.include_bodies {
            return;
        }
        let ray_aabb = inflate_aabb(ray.aabb(), RAY_AABB_PAD);
        for entry in self.0 {
            if !filter.accepts_body(entry.stable_id, entry.body_type, entry.layer_mask) {
                continue;
            }
            let aabb = entry.shape.compute_aabb(entry.transform);
            if !test_bounds_overlap(ray_aabb.lower, ray_aabb.upper, aabb.lower, aabb.upper) {
                continue;
            }
            ray_cast_shape(
                entry.shape,
                entry.transform,
                ray,
                HitSource::Body,
                entry.stable_id,
                out,
            );
        }
    }

    fn shape_cast(
        &self,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        _mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        if !cast.is_valid() || !filter.include_bodies {
            return;
        }
        let swept = cast.swept_aabb();
        for entry in self.0 {
            if !filter.accepts_body(entry.stable_id, entry.body_type, entry.layer_mask) {
                continue;
            }
            let aabb = entry.shape.compute_aabb(entry.transform);
            if !test_bounds_overlap(swept.lower, swept.upper, aabb.lower, aabb.upper) {
                continue;
            }
            shape_cast_shape(
                entry.shape,
                entry.transform,
                cast,
                HitSource::Body,
                entry.stable_id,
                out,
            );
        }
    }

    fn overlap(&self, query: &OverlapQuery<'_>, filter: &QueryFilter, _mode: Mode, out: &mut Vec<QueryHit>) {
        if !query.is_valid() || !filter.include_bodies {
            return;
        }
        let q_aabb = query.aabb();
        for entry in self.0 {
            if !filter.accepts_body(entry.stable_id, entry.body_type, entry.layer_mask) {
                continue;
            }
            let aabb = entry.shape.compute_aabb(entry.transform);
            if !test_bounds_overlap(q_aabb.lower, q_aabb.upper, aabb.lower, aabb.upper) {
                continue;
            }
            overlap_shape(
                entry.shape,
                entry.transform,
                query,
                HitSource::Body,
                entry.stable_id,
                out,
            );
        }
    }

    fn closest_point(
        &self,
        input: ClosestPointInput,
        filter: &QueryFilter,
        _mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        if !input.is_valid() || !filter.include_bodies {
            return;
        }
        for entry in self.0 {
            if !filter.accepts_body(entry.stable_id, entry.body_type, entry.layer_mask) {
                continue;
            }
            if input.max_distance.is_finite() {
                let aabb = entry.shape.compute_aabb(entry.transform);
                if aabb_point_distance_sq(aabb, input.point) > input.max_distance * input.max_distance {
                    continue;
                }
            }
            closest_point_shape(
                entry.shape,
                entry.transform,
                input,
                HitSource::Body,
                entry.stable_id,
                out,
            );
        }
    }

    fn column_extent(&self, xz: [f32; 2], filter: &QueryFilter) -> BodyColumnExtent {
        let mut acc = BodyColumnExtent::Empty;
        if !filter.include_bodies {
            return acc;
        }
        for entry in self.0 {
            if transform_is_finite(entry.transform)
                && filter.accepts_body(entry.stable_id, entry.body_type, entry.layer_mask)
            {
                acc = fold_column_extent(acc, entry.shape.compute_aabb(entry.transform), xz);
            }
        }
        acc
    }
}

/// One placed static [`Shape`] entry in a [`StaticScene`].
#[derive(Clone, Copy, Debug)]
pub struct StaticShapeEntry<'a> {
    /// Stable static geometry identifier.
    pub stable_id: u64,
    /// Layer bitmask.
    pub layer_mask: u32,
    /// World-space transform.
    pub transform: Transform,
    /// Static collision shape (`Mesh`, `HeightField`, `Hull`, `Sphere`, `Capsule`, `HalfSpace`, or
    /// `Compound`).
    pub shape: &'a Shape,
}

/// One placed [`TriangleSource`] entry in a [`StaticScene`] (for example a
/// [`crate::geom::terrain::LayeredTerrain`], [`crate::geom::tris::StaticTriSet`],
/// [`crate::geom::height::HeightGrid`], or [`crate::geom::mesh::Mesh`]).
#[derive(Clone, Copy)]
pub struct StaticTriSourceEntry<'a> {
    /// Stable static geometry identifier.
    pub stable_id: u64,
    /// Layer bitmask.
    pub layer_mask: u32,
    /// World-space transform.
    pub transform: Transform,
    /// Whether rays hit both front and back faces of triangles in this source.
    pub two_sided: bool,
    /// Backing triangle source.
    pub source: &'a (dyn TriangleSource + Sync),
}

impl core::fmt::Debug for StaticTriSourceEntry<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StaticTriSourceEntry")
            .field("stable_id", &self.stable_id)
            .field("layer_mask", &self.layer_mask)
            .field("transform", &self.transform)
            .field("two_sided", &self.two_sided)
            .finish()
    }
}

/// Error from the checked [`StaticScene`] insertion methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaticSceneError {
    /// The `stable_id` is already used by a shape or triangle source in this scene.
    DuplicateId(u64),
}

impl core::fmt::Display for StaticSceneError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::DuplicateId(id) => write!(f, "static scene already holds an object with stable id {id}"),
        }
    }
}

impl std::error::Error for StaticSceneError {}

/// Static geometry collection implementing [`StaticQueryBackend`] over placed D2 [`Shape`]s and
/// [`TriangleSource`] stores.
///
/// Every entry's `stable_id` must be unique across both shapes and triangle sources: the canonical
/// hit order ([`QueryHit::cmp_order`]) uses it as the object key, and two objects sharing an id can
/// emit hits whose keys tie. The `try_push_*` methods enforce this and are the entry point for ids
/// that come from content; the unchecked `push_*` methods leave uniqueness to the caller and
/// assert it in debug builds.
#[derive(Clone, Debug, Default)]
pub struct StaticScene<'a> {
    shapes: Vec<StaticShapeEntry<'a>>,
    tri_sources: Vec<StaticTriSourceEntry<'a>>,
    ids: std::collections::BTreeSet<u64>,
}

impl<'a> StaticScene<'a> {
    /// An empty static scene.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a shape or triangle source with `stable_id` is already registered.
    #[inline]
    #[must_use]
    pub fn contains_id(&self, stable_id: u64) -> bool {
        self.ids.contains(&stable_id)
    }

    /// Add a placed static [`Shape`], refusing a `stable_id` already in the scene.
    ///
    /// # Errors
    ///
    /// [`StaticSceneError::DuplicateId`] when `stable_id` is taken; the scene is unchanged.
    pub fn try_push_shape_with_layer(
        &mut self,
        stable_id: u64,
        layer_mask: u32,
        transform: Transform,
        shape: &'a Shape,
    ) -> Result<&mut Self, StaticSceneError> {
        if !self.ids.insert(stable_id) {
            return Err(StaticSceneError::DuplicateId(stable_id));
        }
        self.shapes.push(StaticShapeEntry {
            stable_id,
            layer_mask,
            transform,
            shape,
        });
        Ok(self)
    }

    /// Add a placed [`TriangleSource`], refusing a `stable_id` already in the scene.
    ///
    /// # Errors
    ///
    /// [`StaticSceneError::DuplicateId`] when `stable_id` is taken; the scene is unchanged.
    pub fn try_push_triangle_source_with(
        &mut self,
        stable_id: u64,
        layer_mask: u32,
        transform: Transform,
        two_sided: bool,
        source: &'a (dyn TriangleSource + Sync),
    ) -> Result<&mut Self, StaticSceneError> {
        if !self.ids.insert(stable_id) {
            return Err(StaticSceneError::DuplicateId(stable_id));
        }
        self.tri_sources.push(StaticTriSourceEntry {
            stable_id,
            layer_mask,
            transform,
            two_sided,
            source,
        });
        Ok(self)
    }

    /// Add a placed static [`Shape`] with `stable_id` on all layers (`u32::MAX`).
    ///
    /// `stable_id` must not already be in the scene (debug builds assert it); use
    /// [`StaticScene::try_push_shape_with_layer`] for ids that are not known to be unique.
    pub fn push_shape(&mut self, stable_id: u64, transform: Transform, shape: &'a Shape) -> &mut Self {
        self.push_shape_with_layer(stable_id, u32::MAX, transform, shape)
    }

    /// Add a placed static [`Shape`] with explicit `layer_mask`.
    ///
    /// `stable_id` must not already be in the scene (debug builds assert it); use
    /// [`StaticScene::try_push_shape_with_layer`] for ids that are not known to be unique.
    pub fn push_shape_with_layer(
        &mut self,
        stable_id: u64,
        layer_mask: u32,
        transform: Transform,
        shape: &'a Shape,
    ) -> &mut Self {
        let fresh = self.ids.insert(stable_id);
        debug_assert!(fresh, "duplicate static stable id {stable_id}");
        self.shapes.push(StaticShapeEntry {
            stable_id,
            layer_mask,
            transform,
            shape,
        });
        self
    }

    /// Add a placed [`TriangleSource`] with `stable_id` on all layers (`u32::MAX`), front-face
    /// culling enabled.
    ///
    /// `stable_id` must not already be in the scene (debug builds assert it); use
    /// [`StaticScene::try_push_triangle_source_with`] for ids that are not known to be unique.
    pub fn push_triangle_source(
        &mut self,
        stable_id: u64,
        transform: Transform,
        source: &'a (dyn TriangleSource + Sync),
    ) -> &mut Self {
        self.push_triangle_source_with(stable_id, u32::MAX, transform, false, source)
    }

    /// Add a placed [`TriangleSource`] with explicit `layer_mask` and `two_sided` ray flag.
    ///
    /// `stable_id` must not already be in the scene (debug builds assert it); use
    /// [`StaticScene::try_push_triangle_source_with`] for ids that are not known to be unique.
    pub fn push_triangle_source_with(
        &mut self,
        stable_id: u64,
        layer_mask: u32,
        transform: Transform,
        two_sided: bool,
        source: &'a (dyn TriangleSource + Sync),
    ) -> &mut Self {
        let fresh = self.ids.insert(stable_id);
        debug_assert!(fresh, "duplicate static stable id {stable_id}");
        self.tri_sources.push(StaticTriSourceEntry {
            stable_id,
            layer_mask,
            transform,
            two_sided,
            source,
        });
        self
    }

    /// Registered static shape entries.
    #[inline]
    #[must_use]
    pub fn shapes(&self) -> &[StaticShapeEntry<'a>] {
        &self.shapes
    }

    /// Registered static triangle source entries.
    #[inline]
    #[must_use]
    pub fn triangle_sources(&self) -> &[StaticTriSourceEntry<'a>] {
        &self.tri_sources
    }
}

impl StaticQueryBackend for StaticScene<'_> {
    fn overlap_contacts(
        &self,
        query: &ContactQuery<'_>,
        _mode: Mode,
        out: &mut Vec<ContactManifold>,
        scratch: &mut ContactScratch,
    ) -> Result<(), ContactQueryError> {
        for entry in &self.shapes {
            if !query.filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            append_shape_contacts(
                query,
                PlacedShape {
                    shape: entry.shape,
                    pose: entry.transform,
                },
                HitSource::Static,
                entry.stable_id,
                scratch,
                out,
            );
        }
        for entry in &self.tri_sources {
            if !query.filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            visit_triangle_contacts(
                PlacedShape {
                    shape: query.shape,
                    pose: query.pose,
                },
                entry.source,
                entry.transform,
                query.margin,
                scratch,
                &mut |mut m| {
                    m.stable_id = entry.stable_id;
                    out.push(m);
                },
            );
        }
        Ok(())
    }

    fn ray_cast(&self, ray: RayInput, filter: &QueryFilter, _mode: Mode, out: &mut Vec<QueryHit>) {
        if !ray.is_valid() || !filter.include_statics {
            return;
        }
        let ray_aabb = inflate_aabb(ray.aabb(), RAY_AABB_PAD);
        for entry in &self.shapes {
            if !filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            let aabb = entry.shape.compute_aabb(entry.transform);
            if !test_bounds_overlap(ray_aabb.lower, ray_aabb.upper, aabb.lower, aabb.upper) {
                continue;
            }
            ray_cast_shape(
                entry.shape,
                entry.transform,
                ray,
                HitSource::Static,
                entry.stable_id,
                out,
            );
        }
        for entry in &self.tri_sources {
            if !filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            let aabb = transform_aabb(entry.transform, entry.source.bounds());
            if !test_bounds_overlap(ray_aabb.lower, ray_aabb.upper, aabb.lower, aabb.upper) {
                continue;
            }
            ray_cast_tri_source(
                entry.source,
                entry.transform,
                ray,
                entry.two_sided,
                HitSource::Static,
                entry.stable_id,
                out,
            );
        }
    }

    fn shape_cast(
        &self,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        _mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        if !cast.is_valid() || !filter.include_statics {
            return;
        }
        let swept = cast.swept_aabb();
        for entry in &self.shapes {
            if !filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            let aabb = entry.shape.compute_aabb(entry.transform);
            if !test_bounds_overlap(swept.lower, swept.upper, aabb.lower, aabb.upper) {
                continue;
            }
            shape_cast_shape(
                entry.shape,
                entry.transform,
                cast,
                HitSource::Static,
                entry.stable_id,
                out,
            );
        }
        for entry in &self.tri_sources {
            if !filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            let aabb = transform_aabb(entry.transform, entry.source.bounds());
            if !test_bounds_overlap(swept.lower, swept.upper, aabb.lower, aabb.upper) {
                continue;
            }
            shape_cast_tri_source(
                entry.source,
                entry.transform,
                cast,
                HitSource::Static,
                entry.stable_id,
                out,
            );
        }
    }

    fn overlap(&self, query: &OverlapQuery<'_>, filter: &QueryFilter, _mode: Mode, out: &mut Vec<QueryHit>) {
        if !query.is_valid() || !filter.include_statics {
            return;
        }
        let q_aabb = query.aabb();
        for entry in &self.shapes {
            if !filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            let aabb = entry.shape.compute_aabb(entry.transform);
            if !test_bounds_overlap(q_aabb.lower, q_aabb.upper, aabb.lower, aabb.upper) {
                continue;
            }
            overlap_shape(
                entry.shape,
                entry.transform,
                query,
                HitSource::Static,
                entry.stable_id,
                out,
            );
        }
        for entry in &self.tri_sources {
            if !filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            let aabb = transform_aabb(entry.transform, entry.source.bounds());
            if !test_bounds_overlap(q_aabb.lower, q_aabb.upper, aabb.lower, aabb.upper) {
                continue;
            }
            overlap_tri_source(
                entry.source,
                entry.transform,
                query,
                HitSource::Static,
                entry.stable_id,
                out,
            );
        }
    }

    fn closest_point(
        &self,
        input: ClosestPointInput,
        filter: &QueryFilter,
        _mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        if !input.is_valid() || !filter.include_statics {
            return;
        }
        for entry in &self.shapes {
            if !filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            if input.max_distance.is_finite() {
                let aabb = entry.shape.compute_aabb(entry.transform);
                if aabb_point_distance_sq(aabb, input.point) > input.max_distance * input.max_distance {
                    continue;
                }
            }
            closest_point_shape(
                entry.shape,
                entry.transform,
                input,
                HitSource::Static,
                entry.stable_id,
                out,
            );
        }
        for entry in &self.tri_sources {
            if !filter.accepts_static(entry.stable_id, entry.layer_mask) {
                continue;
            }
            if input.max_distance.is_finite() {
                let aabb = transform_aabb(entry.transform, entry.source.bounds());
                if aabb_point_distance_sq(aabb, input.point) > input.max_distance * input.max_distance {
                    continue;
                }
            }
            closest_point_tri_source(
                entry.source,
                entry.transform,
                input,
                HitSource::Static,
                entry.stable_id,
                out,
            );
        }
    }
}

/// The single public query facade merging static geometry (`S`) and bodies (`B`) into canonically
/// ordered hit lists ([`QueryHit::cmp_order`]).
///
/// Every query takes `&self`, mutates no saved state, and produces identical hit lists across
/// [`Mode::Strict`], [`Mode::Fast`], any worker count, and any supported architecture.
#[derive(Debug)]
pub struct UnifiedQueryWorld<'a, S: StaticQueryBackend + ?Sized, B: BodyQueryBackend + ?Sized> {
    statics: &'a S,
    bodies: &'a B,
    tap: TapRef<'a>,
}

impl<S: StaticQueryBackend + ?Sized, B: BodyQueryBackend + ?Sized> Clone for UnifiedQueryWorld<'_, S, B> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: StaticQueryBackend + ?Sized, B: BodyQueryBackend + ?Sized> Copy for UnifiedQueryWorld<'_, S, B> {}

impl<'a, S: StaticQueryBackend + ?Sized, B: BodyQueryBackend + ?Sized> UnifiedQueryWorld<'a, S, B> {
    /// Pair a static query backend with a body query backend.
    #[inline]
    #[must_use]
    pub fn new(statics: &'a S, bodies: &'a B) -> Self {
        Self {
            statics,
            bodies,
            tap: TapRef(bodies.capture_tap()),
        }
    }

    /// Report this world's queries to `tap` (with the QUERIES channel on) instead of the body
    /// backend's own tap.
    #[inline]
    #[must_use]
    pub fn with_capture(self, tap: &'a dyn QueryTap) -> Self {
        Self {
            tap: TapRef(Some(tap)),
            ..self
        }
    }

    /// Underlying static backend.
    #[inline]
    #[must_use]
    pub fn statics(&self) -> &'a S {
        self.statics
    }

    /// Underlying body backend.
    #[inline]
    #[must_use]
    pub fn bodies(&self) -> &'a B {
        self.bodies
    }

    /// Ray cast against statics and bodies, writing all hits into `out` in [`QueryHit::cmp_order`].
    pub fn ray_cast_into(&self, ray: RayInput, filter: &QueryFilter, mode: Mode, out: &mut Vec<QueryHit>) {
        let _span = tracing::trace_span!("phys_core.query.ray_cast").entered();
        out.clear();
        if !ray.is_valid() {
            return;
        }
        if filter.include_statics {
            self.statics.ray_cast(ray, filter, mode, out);
        }
        if filter.include_bodies {
            self.bodies.ray_cast(ray, filter, mode, out);
        }
        sort_hits(out);
        if let Some(tap) = self.tap.wants(CaptureChannels::QUERIES) {
            report_query(
                tap,
                QueryKind::Ray,
                ray.origin,
                ray.translation,
                ray.max_fraction,
                filter,
                out,
            );
        }
    }

    /// Ray cast against statics and bodies, returning all hits in [`QueryHit::cmp_order`].
    #[must_use]
    pub fn ray_cast_all(&self, ray: RayInput, filter: &QueryFilter, mode: Mode) -> Vec<QueryHit> {
        let mut out = Vec::new();
        self.ray_cast_into(ray, filter, mode, &mut out);
        out
    }

    /// Earliest ray hit in [`QueryHit::cmp_order`].
    #[must_use]
    pub fn ray_cast_first(&self, ray: RayInput, filter: &QueryFilter, mode: Mode) -> Option<QueryHit> {
        self.ray_cast_all(ray, filter, mode).first().copied()
    }

    /// Linear shape cast against statics and bodies, writing all hits into `out` in
    /// [`QueryHit::cmp_order`].
    pub fn shape_cast_into(
        &self,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        let _span = tracing::trace_span!("phys_core.query.shape_cast").entered();
        out.clear();
        if !cast.is_valid() {
            return;
        }
        if filter.include_statics {
            self.statics.shape_cast(cast, filter, mode, out);
        }
        if filter.include_bodies {
            self.bodies.shape_cast(cast, filter, mode, out);
        }
        sort_hits(out);
        if let Some(tap) = self.tap.wants(CaptureChannels::QUERIES) {
            let bounds = cast.shape.compute_aabb(cast.transform);
            let origin = (bounds.lower + bounds.upper).scale(0.5);
            report_query(
                tap,
                QueryKind::ShapeCast,
                origin,
                cast.translation,
                cast.max_fraction,
                filter,
                out,
            );
        }
    }

    /// Linear shape cast against statics and bodies, returning all hits in [`QueryHit::cmp_order`].
    #[must_use]
    pub fn shape_cast_all(
        &self,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        mode: Mode,
    ) -> Vec<QueryHit> {
        let mut out = Vec::new();
        self.shape_cast_into(cast, filter, mode, &mut out);
        out
    }

    /// Earliest shape-cast hit in [`QueryHit::cmp_order`].
    #[must_use]
    pub fn shape_cast_first(
        &self,
        cast: &ShapeCastInput<'_>,
        filter: &QueryFilter,
        mode: Mode,
    ) -> Option<QueryHit> {
        self.shape_cast_all(cast, filter, mode).first().copied()
    }

    /// Instantaneous overlap query against statics and bodies, writing all hits into `out` in
    /// [`QueryHit::cmp_order`].
    pub fn overlap_into(
        &self,
        query: &OverlapQuery<'_>,
        filter: &QueryFilter,
        mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        let _span = tracing::trace_span!("phys_core.query.overlap").entered();
        out.clear();
        if !query.is_valid() {
            return;
        }
        if filter.include_statics {
            self.statics.overlap(query, filter, mode, out);
        }
        if filter.include_bodies {
            self.bodies.overlap(query, filter, mode, out);
        }
        sort_hits(out);
        if let Some(tap) = self.tap.wants(CaptureChannels::QUERIES) {
            report_query(
                tap,
                QueryKind::Overlap,
                query.transform.p,
                Vec3::ZERO,
                0.0,
                filter,
                out,
            );
        }
    }

    /// Instantaneous overlap query returning all hits in [`QueryHit::cmp_order`].
    #[must_use]
    pub fn overlap_all(&self, query: &OverlapQuery<'_>, filter: &QueryFilter, mode: Mode) -> Vec<QueryHit> {
        let mut out = Vec::new();
        self.overlap_into(query, filter, mode, &mut out);
        out
    }

    /// Whether any static object or body passing `filter` overlaps `query`.
    #[must_use]
    pub fn overlap_any(&self, query: &OverlapQuery<'_>, filter: &QueryFilter, mode: Mode) -> bool {
        !self.overlap_all(query, filter, mode).is_empty()
    }

    /// Closest-point query against statics and bodies within `input.max_distance`, writing all
    /// qualifying hits into `out` in [`QueryHit::cmp_order`] (`fraction` = distance in meters).
    pub fn closest_point_into(
        &self,
        input: ClosestPointInput,
        filter: &QueryFilter,
        mode: Mode,
        out: &mut Vec<QueryHit>,
    ) {
        let _span = tracing::trace_span!("phys_core.query.closest_point").entered();
        out.clear();
        if !input.is_valid() {
            return;
        }
        if filter.include_statics {
            self.statics.closest_point(input, filter, mode, out);
        }
        if filter.include_bodies {
            self.bodies.closest_point(input, filter, mode, out);
        }
        sort_hits(out);
        if let Some(tap) = self.tap.wants(CaptureChannels::QUERIES) {
            report_query(
                tap,
                QueryKind::ClosestPoint,
                input.point,
                Vec3::ZERO,
                input.max_distance,
                filter,
                out,
            );
        }
    }

    /// Closest-point query returning all qualifying hits in [`QueryHit::cmp_order`].
    #[must_use]
    pub fn closest_point_all(
        &self,
        input: ClosestPointInput,
        filter: &QueryFilter,
        mode: Mode,
    ) -> Vec<QueryHit> {
        let mut out = Vec::new();
        self.closest_point_into(input, filter, mode, &mut out);
        out
    }

    /// Closest single hit within `input.max_distance` in [`QueryHit::cmp_order`].
    #[must_use]
    pub fn closest_point_first(
        &self,
        input: ClosestPointInput,
        filter: &QueryFilter,
        mode: Mode,
    ) -> Option<QueryHit> {
        self.closest_point_all(input, filter, mode).first().copied()
    }
}

/// Hand one finished query to a capture tap. Runs only with an observer attached and QUERIES on.
#[cold]
fn report_query(
    tap: &dyn QueryTap,
    kind: QueryKind,
    origin: Vec3,
    translation: Vec3,
    max_fraction: f32,
    filter: &QueryFilter,
    hits: &[QueryHit],
) {
    let hits: Vec<QueryHitRecord> = hits
        .iter()
        .map(|h| QueryHitRecord {
            id: h.stable_id,
            is_static: h.source == HitSource::Static,
            fraction: h.fraction,
            point: [h.point.x, h.point.y, h.point.z],
            normal: [h.normal.x, h.normal.y, h.normal.z],
        })
        .collect();
    tap.capture_query(&QueryRecord {
        kind,
        origin: [origin.x, origin.y, origin.z],
        translation: [translation.x, translation.y, translation.z],
        max_fraction,
        filter: FilterRecord {
            mask: u64::from(filter.layer_mask),
            category: 0,
            include_statics: filter.include_statics,
            include_bodies: filter.include_bodies,
        },
        hits: &hits,
    });
}

// ---------------------------------------------------------------------------
// Shape-level Strict query helpers (reusing narrow::distance, narrow::triangle
// and TriangleSource)
// ---------------------------------------------------------------------------

#[inline]
pub(crate) fn transform_is_finite(xf: Transform) -> bool {
    xf.p.is_finite() && xf.q.v.is_finite() && xf.q.s.is_finite()
}

#[inline]
pub(crate) fn inflate_aabb(aabb: Aabb, pad: f32) -> Aabb {
    let e = Vec3::new(pad, pad, pad);
    Aabb {
        lower: aabb.lower - e,
        upper: aabb.upper + e,
    }
}

#[inline]
pub(crate) fn aabb_point_distance_sq(aabb: Aabb, p: Vec3) -> f32 {
    let cx = det_clamp(p.x, aabb.lower.x, aabb.upper.x);
    let cy = det_clamp(p.y, aabb.lower.y, aabb.upper.y);
    let cz = det_clamp(p.z, aabb.lower.z, aabb.upper.z);
    let dx = p.x - cx;
    let dy = p.y - cy;
    let dz = p.z - cz;
    dx * dx + dy * dy + dz * dz
}

/// Transform a world-space ray into a target's local frame.
#[inline]
fn ray_to_local(xf: Transform, ray: RayInput) -> RayInput {
    RayInput {
        origin: inv_transform_point(xf, ray.origin),
        translation: inv_rotate_vector(xf.q, ray.translation),
        max_fraction: ray.max_fraction,
    }
}

/// Ray cast against one placed [`Shape`].
pub(crate) fn ray_cast_shape(
    shape: &Shape,
    xf: Transform,
    ray: RayInput,
    source: HitSource,
    stable_id: u64,
    out: &mut Vec<QueryHit>,
) {
    let local = ray_to_local(xf, ray);
    match shape {
        Shape::Sphere(s) => {
            if let Some(hit) = ray_vs_sphere(local, *s) {
                out.push(local_hit_to_world(xf, hit, source, stable_id, 0, 0));
            }
        }
        Shape::Capsule(c) => {
            if let Some((hit, feat)) = ray_vs_capsule(local, *c) {
                out.push(local_hit_to_world(xf, hit, source, stable_id, feat, 0));
            }
        }
        Shape::Hull(h) => {
            if let Some((hit, face)) = ray_vs_hull(local, h) {
                out.push(local_hit_to_world(xf, hit, source, stable_id, face, 0));
            }
        }
        Shape::HalfSpace(plane) => {
            if let Some(hit) = ray_vs_half_space(local, *plane) {
                out.push(local_hit_to_world(xf, hit, source, stable_id, 0, 0));
            }
        }
        Shape::Mesh(mesh) => {
            ray_cast_tri_source(mesh, xf, ray, false, source, stable_id, out);
        }
        Shape::HeightField(hf) => {
            ray_cast_tri_source(hf, xf, ray, false, source, stable_id, out);
        }
        Shape::Compound(compound) => {
            let local_aabb = inflate_aabb(local.aabb(), RAY_AABB_PAD);
            for child_idx in compound.overlapping_children(local_aabb) {
                if let Some(child) = compound.child(child_idx) {
                    let child_xf = mul_transforms(xf, child.transform);
                    let start_len = out.len();
                    ray_cast_shape(&child.shape, child_xf, ray, source, stable_id, out);
                    tag_target_child(&mut out[start_len..], child, child_idx);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct LocalHit {
    fraction: f32,
    point: Vec3,
    normal: Vec3,
    started_overlapping: bool,
}

/// Key hits produced against compound child `child_idx`: a convex child yields at most one hit, so
/// its index becomes the feature id; a mesh child keeps its own triangle ids as the feature id and
/// records its index in [`QueryHit::child_id`].
fn tag_target_child(hits: &mut [QueryHit], child: &CompoundChild, child_idx: usize) {
    let idx = child_index_u32(child_idx);
    let is_mesh = matches!(child.shape, Shape::Mesh(_));
    for hit in hits {
        if is_mesh {
            hit.child_id = idx;
        } else {
            hit.feature_id = idx;
        }
    }
}

/// Record which child of a compound query shape produced `hits`.
fn tag_query_child(hits: &mut [QueryHit], query_child_idx: usize) {
    let idx = child_index_u32(query_child_idx);
    for hit in hits {
        hit.query_child_id = idx;
    }
}

/// Compound child index as a `u32` key. Compound construction bounds the child count far below
/// `u32::MAX`, so the saturating fallback is unreachable and only keeps the conversion total.
#[inline]
fn child_index_u32(idx: usize) -> u32 {
    u32::try_from(idx).unwrap_or(NO_CHILD_ID - 1)
}

#[inline]
fn local_hit_to_world(
    xf: Transform,
    hit: LocalHit,
    source: HitSource,
    stable_id: u64,
    feature_id: u32,
    material: u16,
) -> QueryHit {
    let world_normal = if hit.normal == Vec3::ZERO {
        Vec3::ZERO
    } else {
        rotate_vector(xf.q, hit.normal).normalize()
    };
    QueryHit {
        fraction: hit.fraction,
        point: transform_point(xf, hit.point),
        normal: world_normal,
        source,
        stable_id,
        feature_id,
        child_id: NO_CHILD_ID,
        query_child_id: NO_CHILD_ID,
        material,
        started_overlapping: hit.started_overlapping,
    }
    .canonicalize()
}

fn ray_vs_sphere(ray: RayInput, s: Sphere) -> Option<LocalHit> {
    let m = ray.origin - s.center;
    let c = m.dot(m) - s.radius * s.radius;
    if c <= 0.0 {
        return Some(LocalHit {
            fraction: 0.0,
            point: ray.origin,
            normal: Vec3::ZERO,
            started_overlapping: true,
        });
    }
    let d = ray.translation;
    let a = d.dot(d);
    let b = m.dot(d);
    if a <= 0.0 || b >= 0.0 {
        return None;
    }
    let disc = b * b - a * c;
    if disc < 0.0 {
        return None;
    }
    let t = (-b - sqrt(disc)) / a;
    if t < 0.0 || t > ray.max_fraction {
        return None;
    }
    let p = ray.origin + d.scale(t);
    let n = (p - s.center).normalize();
    Some(LocalHit {
        fraction: t,
        point: p,
        normal: n,
        started_overlapping: false,
    })
}

fn ray_vs_capsule(ray: RayInput, cap: Capsule) -> Option<(LocalHit, u32)> {
    let ab = cap.center2 - cap.center1;
    let ab_len2 = ab.length_squared();
    if ab_len2 <= TINY_SQ {
        return ray_vs_sphere(
            ray,
            Sphere {
                center: cap.center1,
                radius: cap.radius,
            },
        )
        .map(|h| (h, 0));
    }

    // Check if ray origin already lies inside the capsule.
    let ao = ray.origin - cap.center1;
    let proj = det_clamp(ao.dot(ab) / ab_len2, 0.0, 1.0);
    let closest_on_seg = cap.center1 + ab.scale(proj);
    let diff = ray.origin - closest_on_seg;
    if diff.length_squared() <= cap.radius * cap.radius {
        return Some((
            LocalHit {
                fraction: 0.0,
                point: ray.origin,
                normal: Vec3::ZERO,
                started_overlapping: true,
            },
            0,
        ));
    }

    let mut best: Option<(LocalHit, u32)> = None;
    let mut consider = |cand: LocalHit, feat: u32| {
        let take = match best {
            None => true,
            Some((cur, cur_feat)) => {
                let ord = det_cmp(cand.fraction, cur.fraction);
                ord == Ordering::Less || (ord == Ordering::Equal && feat < cur_feat)
            }
        };
        if take {
            best = Some((cand, feat));
        }
    };

    // Cylinder body (feature 0): solve |(ao + t*d) - proj_ab(ao + t*d)|^2 = r^2.
    let inv_ab2 = 1.0 / ab_len2;
    let d = ray.translation;
    let d_dot_ab = d.dot(ab);
    let ao_dot_ab = ao.dot(ab);
    let d_perp = d - ab.scale(d_dot_ab * inv_ab2);
    let ao_perp = ao - ab.scale(ao_dot_ab * inv_ab2);
    let a = d_perp.dot(d_perp);
    let b = ao_perp.dot(d_perp);
    let c = ao_perp.dot(ao_perp) - cap.radius * cap.radius;
    if a > TINY_SQ && b < 0.0 {
        let disc = b * b - a * c;
        if disc >= 0.0 {
            let t = (-b - sqrt(disc)) / a;
            if t >= 0.0 && t <= ray.max_fraction {
                let p = ray.origin + d.scale(t);
                let s = (p - cap.center1).dot(ab) * inv_ab2;
                if (0.0..=1.0).contains(&s) {
                    let axis_pt = cap.center1 + ab.scale(s);
                    let n = (p - axis_pt).normalize();
                    consider(
                        LocalHit {
                            fraction: t,
                            point: p,
                            normal: n,
                            started_overlapping: false,
                        },
                        0,
                    );
                }
            }
        }
    }

    // Endcap spheres (features 1 and 2).
    if let Some(h1) = ray_vs_sphere(
        ray,
        Sphere {
            center: cap.center1,
            radius: cap.radius,
        },
    ) {
        consider(h1, 1);
    }
    if let Some(h2) = ray_vs_sphere(
        ray,
        Sphere {
            center: cap.center2,
            radius: cap.radius,
        },
    ) {
        consider(h2, 2);
    }

    best
}

fn ray_vs_hull(ray: RayInput, hull: &Hull) -> Option<(LocalHit, u32)> {
    if hull.planes.is_empty() {
        return None;
    }
    let mut t_min = 0.0f32;
    let mut t_max = ray.max_fraction;
    let mut enter_face: Option<usize> = None;
    let mut inside = true;

    for (face_idx, plane) in hull.planes.iter().enumerate() {
        let dist = plane.normal.dot(ray.origin) - plane.offset;
        let denom = plane.normal.dot(ray.translation);
        if dist > 0.0 {
            inside = false;
        }
        if denom == 0.0 {
            if dist > 0.0 {
                return None;
            }
            continue;
        }
        let t = -dist / denom;
        if denom < 0.0 {
            if t > t_min {
                t_min = t;
                enter_face = Some(face_idx);
            }
        } else if t < t_max {
            t_max = t;
        }
        if t_min > t_max {
            return None;
        }
    }

    if inside {
        return Some((
            LocalHit {
                fraction: 0.0,
                point: ray.origin,
                normal: Vec3::ZERO,
                started_overlapping: true,
            },
            0,
        ));
    }

    let face_idx = enter_face?;
    if t_min < 0.0 || t_min > ray.max_fraction {
        return None;
    }
    let p = ray.origin + ray.translation.scale(t_min);
    let n = hull.planes[face_idx].normal;
    Some((
        LocalHit {
            fraction: t_min,
            point: p,
            normal: n,
            started_overlapping: false,
        },
        face_idx as u32,
    ))
}

fn ray_vs_half_space(ray: RayInput, plane: Plane) -> Option<LocalHit> {
    let dist = plane.normal.dot(ray.origin) - plane.offset;
    if dist <= 0.0 {
        return Some(LocalHit {
            fraction: 0.0,
            point: ray.origin,
            normal: Vec3::ZERO,
            started_overlapping: true,
        });
    }
    let denom = plane.normal.dot(ray.translation);
    if denom >= 0.0 {
        return None;
    }
    let t = -dist / denom;
    if t < 0.0 || t > ray.max_fraction {
        return None;
    }
    Some(LocalHit {
        fraction: t,
        point: ray.origin + ray.translation.scale(t),
        normal: plane.normal,
        started_overlapping: false,
    })
}

/// Moller-Trumbore ray-triangle test over `t` in `[0, ray.max_fraction]`.
fn ray_vs_triangle(ray: RayInput, v0: Vec3, v1: Vec3, v2: Vec3, two_sided: bool) -> Option<LocalHit> {
    let e1 = v1 - v0;
    let e2 = v2 - v0;
    let h = ray.translation.cross(e2);
    let a = e1.dot(h);
    if two_sided {
        if a.abs() <= TINY_SQ {
            return None;
        }
    } else if a <= TINY_SQ {
        return None;
    }
    let inv_a = 1.0 / a;
    let s = ray.origin - v0;
    let u = inv_a * s.dot(h);
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = s.cross(e1);
    let v = inv_a * ray.translation.dot(q);
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = inv_a * e2.dot(q);
    if t < 0.0 || t > ray.max_fraction {
        return None;
    }
    let mut n = e1.cross(e2).normalize();
    if a < 0.0 {
        n = -n;
    }
    Some(LocalHit {
        fraction: t,
        point: ray.origin + ray.translation.scale(t),
        normal: n,
        started_overlapping: t == 0.0,
    })
}

fn ray_cast_tri_source(
    tri_source: &dyn TriangleSource,
    xf: Transform,
    ray: RayInput,
    two_sided: bool,
    source: HitSource,
    stable_id: u64,
    out: &mut Vec<QueryHit>,
) {
    let local = ray_to_local(xf, ray);
    let local_aabb = inflate_aabb(local.aabb(), RAY_AABB_PAD);
    tri_source.visit_overlaps(local_aabb, &mut |tri| {
        if let Some(hit) = ray_vs_triangle(
            local,
            tri.vertices[0],
            tri.vertices[1],
            tri.vertices[2],
            two_sided,
        ) {
            out.push(local_hit_to_world(
                xf,
                hit,
                source,
                stable_id,
                tri.id,
                u16::from(tri.material),
            ));
        }
        true
    });
}

// ---------------------------------------------------------------------------
// Shape cast helpers
// ---------------------------------------------------------------------------

fn convex_proxy<'a>(shape: &'a Shape, buf: &'a mut [Vec3; 2]) -> Option<ShapeProxy<'a>> {
    match shape {
        Shape::Sphere(s) => {
            buf[0] = s.center;
            Some(ShapeProxy::new(&buf[..1], s.radius))
        }
        Shape::Capsule(c) => {
            buf[0] = c.center1;
            buf[1] = c.center2;
            Some(ShapeProxy::new(&buf[..2], c.radius))
        }
        Shape::Hull(h) if !h.points.is_empty() => Some(ShapeProxy::new(&h.points, 0.0)),
        _ => None,
    }
}

pub(crate) fn shape_cast_shape(
    target: &Shape,
    target_xf: Transform,
    cast: &ShapeCastInput<'_>,
    source: HitSource,
    stable_id: u64,
    out: &mut Vec<QueryHit>,
) {
    // If the moving cast shape itself is a compound, cast each convex child independently.
    if let Shape::Compound(cast_comp) = cast.shape {
        for (query_child_idx, child) in cast_comp.children().iter().enumerate() {
            let child_cast = ShapeCastInput {
                shape: &child.shape,
                transform: mul_transforms(cast.transform, child.transform),
                translation: cast.translation,
                max_fraction: cast.max_fraction,
            };
            let start_len = out.len();
            shape_cast_shape(target, target_xf, &child_cast, source, stable_id, out);
            tag_query_child(&mut out[start_len..], query_child_idx);
        }
        return;
    }

    match target {
        Shape::Sphere(_) | Shape::Capsule(_) | Shape::Hull(_) => {
            let mut buf_a = [Vec3::ZERO; 2];
            let mut buf_b = [Vec3::ZERO; 2];
            let (Some(proxy_a), Some(proxy_b)) = (
                convex_proxy(target, &mut buf_a),
                convex_proxy(cast.shape, &mut buf_b),
            ) else {
                return;
            };
            let rel_xf = inv_mul_transforms(target_xf, cast.transform);
            let local_trans = inv_rotate_vector(target_xf.q, cast.translation);
            let res = gjk_shape_cast(&ShapeCastPairInput {
                proxy_a,
                proxy_b,
                transform: rel_xf,
                translation_b: local_trans,
                max_fraction: cast.max_fraction,
                can_encroach: false,
            });
            if res.hit && res.fraction <= cast.max_fraction {
                out.push(local_hit_to_world(
                    target_xf,
                    LocalHit {
                        fraction: res.fraction,
                        point: res.point,
                        normal: res.normal,
                        started_overlapping: res.fraction == 0.0 && res.normal == Vec3::ZERO,
                    },
                    source,
                    stable_id,
                    0,
                    0,
                ));
            }
        }
        Shape::HalfSpace(plane) => {
            let mut buf_b = [Vec3::ZERO; 2];
            let Some(proxy_b) = convex_proxy(cast.shape, &mut buf_b) else {
                return;
            };
            if let Some(hit) = cast_proxy_vs_half_space(proxy_b, target_xf, cast, *plane) {
                out.push(local_hit_to_world(target_xf, hit, source, stable_id, 0, 0));
            }
        }
        Shape::Mesh(mesh) => {
            shape_cast_tri_source(mesh, target_xf, cast, source, stable_id, out);
        }
        Shape::HeightField(hf) => {
            shape_cast_tri_source(hf, target_xf, cast, source, stable_id, out);
        }
        Shape::Compound(comp) => {
            let local_swept = transform_aabb(invert_transform(target_xf), cast.swept_aabb());
            for child_idx in comp.overlapping_children(local_swept) {
                if let Some(child) = comp.child(child_idx) {
                    let child_xf = mul_transforms(target_xf, child.transform);
                    let start_len = out.len();
                    shape_cast_shape(&child.shape, child_xf, cast, source, stable_id, out);
                    tag_target_child(&mut out[start_len..], child, child_idx);
                }
            }
        }
    }
}

fn cast_proxy_vs_half_space(
    proxy_b: ShapeProxy<'_>,
    target_xf: Transform,
    cast: &ShapeCastInput<'_>,
    plane: Plane,
) -> Option<LocalHit> {
    let rel_xf = inv_mul_transforms(target_xf, cast.transform);
    let local_trans = inv_rotate_vector(target_xf.q, cast.translation);

    // Find the deepest vertex of proxy_b along -plane.normal in target local space.
    let mut min_signed = f32::INFINITY;
    let mut deepest_pt = Vec3::ZERO;
    for &pt in proxy_b.points {
        let p_in_a = transform_point(rel_xf, pt);
        let d = plane.normal.dot(p_in_a) - plane.offset - proxy_b.radius;
        if d < min_signed {
            min_signed = d;
            deepest_pt = p_in_a - plane.normal.scale(proxy_b.radius);
        }
    }
    if min_signed <= 0.0 {
        return Some(LocalHit {
            fraction: 0.0,
            point: deepest_pt,
            normal: Vec3::ZERO,
            started_overlapping: true,
        });
    }
    let denom = plane.normal.dot(local_trans);
    if denom >= 0.0 {
        return None;
    }
    let t = -min_signed / denom;
    if t < 0.0 || t > cast.max_fraction {
        return None;
    }
    Some(LocalHit {
        fraction: t,
        point: deepest_pt + local_trans.scale(t),
        normal: plane.normal,
        started_overlapping: false,
    })
}

fn shape_cast_tri_source(
    tri_source: &dyn TriangleSource,
    target_xf: Transform,
    cast: &ShapeCastInput<'_>,
    source: HitSource,
    stable_id: u64,
    out: &mut Vec<QueryHit>,
) {
    if let Shape::Compound(cast_comp) = cast.shape {
        for (query_child_idx, child) in cast_comp.children().iter().enumerate() {
            let child_cast = ShapeCastInput {
                shape: &child.shape,
                transform: mul_transforms(cast.transform, child.transform),
                translation: cast.translation,
                max_fraction: cast.max_fraction,
            };
            let start_len = out.len();
            shape_cast_tri_source(tri_source, target_xf, &child_cast, source, stable_id, out);
            tag_query_child(&mut out[start_len..], query_child_idx);
        }
        return;
    }
    let mut buf_b = [Vec3::ZERO; 2];
    let Some(proxy_b) = convex_proxy(cast.shape, &mut buf_b) else {
        return;
    };
    let rel_xf = inv_mul_transforms(target_xf, cast.transform);
    let local_trans = inv_rotate_vector(target_xf.q, cast.translation);
    let start_local = cast.shape.compute_aabb(rel_xf);
    let delta_local = local_trans.scale(cast.max_fraction);
    let end_local = Aabb {
        lower: start_local.lower + delta_local,
        upper: start_local.upper + delta_local,
    };
    let local_swept = Aabb {
        lower: start_local.lower.min(end_local.lower),
        upper: start_local.upper.max(end_local.upper),
    };

    tri_source.visit_overlaps(local_swept, &mut |tri| {
        let proxy_a = ShapeProxy::new(&tri.vertices, 0.0);
        let res = gjk_shape_cast(&ShapeCastPairInput {
            proxy_a,
            proxy_b,
            transform: rel_xf,
            translation_b: local_trans,
            max_fraction: cast.max_fraction,
            can_encroach: false,
        });
        if res.hit && res.fraction <= cast.max_fraction {
            out.push(local_hit_to_world(
                target_xf,
                LocalHit {
                    fraction: res.fraction,
                    point: res.point,
                    normal: res.normal,
                    started_overlapping: res.fraction == 0.0 && res.normal == Vec3::ZERO,
                },
                source,
                stable_id,
                tri.id,
                u16::from(tri.material),
            ));
        }
        true
    });
}

// ---------------------------------------------------------------------------
// Overlap helpers
// ---------------------------------------------------------------------------

pub(crate) fn overlap_shape(
    target: &Shape,
    target_xf: Transform,
    query: &OverlapQuery<'_>,
    source: HitSource,
    stable_id: u64,
    out: &mut Vec<QueryHit>,
) {
    if let Shape::Compound(q_comp) = query.shape {
        for (query_child_idx, child) in q_comp.children().iter().enumerate() {
            let child_q = OverlapQuery {
                shape: &child.shape,
                transform: mul_transforms(query.transform, child.transform),
            };
            let start_len = out.len();
            overlap_shape(target, target_xf, &child_q, source, stable_id, out);
            tag_query_child(&mut out[start_len..], query_child_idx);
        }
        return;
    }

    match target {
        Shape::Sphere(_) | Shape::Capsule(_) | Shape::Hull(_) => {
            let mut buf_a = [Vec3::ZERO; 2];
            let mut buf_b = [Vec3::ZERO; 2];
            let (Some(proxy_a), Some(proxy_b)) = (
                convex_proxy(target, &mut buf_a),
                convex_proxy(query.shape, &mut buf_b),
            ) else {
                return;
            };
            let rel_xf = inv_mul_transforms(target_xf, query.transform);
            let mut cache = SimplexCache::default();
            let dist = shape_distance(
                &DistanceInput {
                    proxy_a,
                    proxy_b,
                    transform: rel_xf,
                    use_radii: true,
                },
                &mut cache,
                None,
            );
            if dist.distance == 0.0 {
                out.push(local_hit_to_world(
                    target_xf,
                    LocalHit {
                        fraction: 0.0,
                        point: dist.point_a,
                        normal: Vec3::ZERO,
                        started_overlapping: true,
                    },
                    source,
                    stable_id,
                    0,
                    0,
                ));
            }
        }
        Shape::HalfSpace(plane) => {
            let mut buf_b = [Vec3::ZERO; 2];
            let Some(proxy_b) = convex_proxy(query.shape, &mut buf_b) else {
                return;
            };
            let rel_xf = inv_mul_transforms(target_xf, query.transform);
            let mut min_signed = f32::INFINITY;
            let mut deepest_pt = Vec3::ZERO;
            for &pt in proxy_b.points {
                let p_in_a = transform_point(rel_xf, pt);
                let d = plane.normal.dot(p_in_a) - plane.offset - proxy_b.radius;
                if d < min_signed {
                    min_signed = d;
                    deepest_pt = p_in_a - plane.normal.scale(proxy_b.radius);
                }
            }
            if min_signed <= 0.0 {
                out.push(local_hit_to_world(
                    target_xf,
                    LocalHit {
                        fraction: 0.0,
                        point: deepest_pt,
                        normal: plane.normal,
                        started_overlapping: true,
                    },
                    source,
                    stable_id,
                    0,
                    0,
                ));
            }
        }
        Shape::Mesh(mesh) => {
            overlap_tri_source(mesh, target_xf, query, source, stable_id, out);
        }
        Shape::HeightField(hf) => {
            overlap_tri_source(hf, target_xf, query, source, stable_id, out);
        }
        Shape::Compound(comp) => {
            let local_aabb = transform_aabb(invert_transform(target_xf), query.aabb());
            for child_idx in comp.overlapping_children(local_aabb) {
                if let Some(child) = comp.child(child_idx) {
                    let child_xf = mul_transforms(target_xf, child.transform);
                    let start_len = out.len();
                    overlap_shape(&child.shape, child_xf, query, source, stable_id, out);
                    tag_target_child(&mut out[start_len..], child, child_idx);
                }
            }
        }
    }
}

fn overlap_tri_source(
    tri_source: &dyn TriangleSource,
    target_xf: Transform,
    query: &OverlapQuery<'_>,
    source: HitSource,
    stable_id: u64,
    out: &mut Vec<QueryHit>,
) {
    if let Shape::Compound(q_comp) = query.shape {
        for (query_child_idx, child) in q_comp.children().iter().enumerate() {
            let child_q = OverlapQuery {
                shape: &child.shape,
                transform: mul_transforms(query.transform, child.transform),
            };
            let start_len = out.len();
            overlap_tri_source(tri_source, target_xf, &child_q, source, stable_id, out);
            tag_query_child(&mut out[start_len..], query_child_idx);
        }
        return;
    }
    let mut buf_b = [Vec3::ZERO; 2];
    let Some(proxy_b) = convex_proxy(query.shape, &mut buf_b) else {
        return;
    };
    let rel_xf = inv_mul_transforms(target_xf, query.transform);
    let local_aabb = query.shape.compute_aabb(rel_xf);
    tri_source.visit_overlaps(local_aabb, &mut |tri| {
        let proxy_a = ShapeProxy::new(&tri.vertices, 0.0);
        let mut cache = SimplexCache::default();
        let dist = shape_distance(
            &DistanceInput {
                proxy_a,
                proxy_b,
                transform: rel_xf,
                use_radii: true,
            },
            &mut cache,
            None,
        );
        if dist.distance == 0.0 {
            let n = (tri.vertices[1] - tri.vertices[0])
                .cross(tri.vertices[2] - tri.vertices[0])
                .normalize();
            out.push(local_hit_to_world(
                target_xf,
                LocalHit {
                    fraction: 0.0,
                    point: dist.point_a,
                    normal: n,
                    started_overlapping: true,
                },
                source,
                stable_id,
                tri.id,
                u16::from(tri.material),
            ));
        }
        true
    });
}

// ---------------------------------------------------------------------------
// Closest-point helpers
// ---------------------------------------------------------------------------

pub(crate) fn closest_point_shape(
    target: &Shape,
    target_xf: Transform,
    input: ClosestPointInput,
    source: HitSource,
    stable_id: u64,
    out: &mut Vec<QueryHit>,
) {
    let local_pt = inv_transform_point(target_xf, input.point);
    match target {
        Shape::Sphere(_) | Shape::Capsule(_) | Shape::Hull(_) => {
            let mut buf_a = [Vec3::ZERO; 2];
            let Some(proxy_a) = convex_proxy(target, &mut buf_a) else {
                return;
            };
            let pt_arr = [local_pt];
            let proxy_b = ShapeProxy::new(&pt_arr, 0.0);
            let mut cache = SimplexCache::default();
            let dist = shape_distance(
                &DistanceInput {
                    proxy_a,
                    proxy_b,
                    transform: Transform::IDENTITY,
                    use_radii: true,
                },
                &mut cache,
                None,
            );
            if dist.distance <= input.max_distance {
                let inside = dist.distance == 0.0;
                let normal = if inside { Vec3::ZERO } else { dist.normal };
                out.push(local_hit_to_world(
                    target_xf,
                    LocalHit {
                        fraction: dist.distance,
                        point: if inside { local_pt } else { dist.point_a },
                        normal,
                        started_overlapping: inside,
                    },
                    source,
                    stable_id,
                    0,
                    0,
                ));
            }
        }
        Shape::HalfSpace(plane) => {
            let signed = plane.normal.dot(local_pt) - plane.offset;
            if signed <= 0.0 {
                out.push(local_hit_to_world(
                    target_xf,
                    LocalHit {
                        fraction: 0.0,
                        point: local_pt,
                        normal: plane.normal,
                        started_overlapping: true,
                    },
                    source,
                    stable_id,
                    0,
                    0,
                ));
            } else if signed <= input.max_distance {
                let proj = local_pt - plane.normal.scale(signed);
                out.push(local_hit_to_world(
                    target_xf,
                    LocalHit {
                        fraction: signed,
                        point: proj,
                        normal: plane.normal,
                        started_overlapping: false,
                    },
                    source,
                    stable_id,
                    0,
                    0,
                ));
            }
        }
        Shape::Mesh(mesh) => {
            closest_point_tri_source(mesh, target_xf, input, source, stable_id, out);
        }
        Shape::HeightField(hf) => {
            closest_point_tri_source(hf, target_xf, input, source, stable_id, out);
        }
        Shape::Compound(comp) => {
            let search = if input.max_distance.is_finite() {
                let e = Vec3::new(input.max_distance, input.max_distance, input.max_distance);
                Aabb {
                    lower: local_pt - e,
                    upper: local_pt + e,
                }
            } else {
                comp.bounds()
            };
            for child_idx in comp.overlapping_children(search) {
                if let Some(child) = comp.child(child_idx) {
                    let child_xf = mul_transforms(target_xf, child.transform);
                    let start_len = out.len();
                    closest_point_shape(&child.shape, child_xf, input, source, stable_id, out);
                    tag_target_child(&mut out[start_len..], child, child_idx);
                }
            }
        }
    }
}

fn closest_point_tri_source(
    tri_source: &dyn TriangleSource,
    target_xf: Transform,
    input: ClosestPointInput,
    source: HitSource,
    stable_id: u64,
    out: &mut Vec<QueryHit>,
) {
    let local_pt = inv_transform_point(target_xf, input.point);
    let search = if input.max_distance.is_finite() {
        let e = Vec3::new(input.max_distance, input.max_distance, input.max_distance);
        Aabb {
            lower: local_pt - e,
            upper: local_pt + e,
        }
    } else {
        tri_source.bounds()
    };
    tri_source.visit_overlaps(search, &mut |tri| {
        let tp = closest_point_on_triangle(tri.vertices[0], tri.vertices[1], tri.vertices[2], local_pt);
        let diff = local_pt - tp.point;
        let d2 = diff.length_squared();
        let d = sqrt(d2);
        if d <= input.max_distance {
            let normal = if d2 > TINY_SQ {
                diff.scale(1.0 / d)
            } else {
                (tri.vertices[1] - tri.vertices[0])
                    .cross(tri.vertices[2] - tri.vertices[0])
                    .normalize()
            };
            out.push(local_hit_to_world(
                target_xf,
                LocalHit {
                    fraction: d,
                    point: tp.point,
                    normal,
                    started_overlapping: d == 0.0,
                },
                source,
                stable_id,
                tri.id,
                u16::from(tri.material),
            ));
        }
        true
    });
}

/// Parameters for [`probe_body_floors`].
pub(crate) struct BodyFloorProbe {
    pub xz: [f32; 2],
    pub min_y: f32,
    pub max_y: f32,
    pub min_normal_y: f32,
    pub layer_mask: u32,
    pub exclude_body: Option<u64>,
    pub body_types: BodyTypeMask,
    pub mode: Mode,
}

/// Smallest step that moves `y` at least four representable values away from it, and never less
/// than the 1/16 m clearance the probe uses at ordinary coordinates.
#[inline]
fn probe_clearance(y: f32) -> f32 {
    let a = y.abs();
    let ulp = f32::from_bits(a.to_bits() + 1) - a;
    let four_ulp = ulp * 4.0;
    if four_ulp > 0.0625 { four_ulp } else { 0.0625 }
}

/// Helper used by [`crate::query::layered::LayeredGround`] to probe body floors in the inclusive
/// vertical column `[min_y, max_y]`.
///
/// The probe ray starts [`probe_clearance`] above `max_y`, so a body top exactly at `max_y` is an
/// impact hit with its outward normal rather than a zero-normal initial overlap; at large
/// coordinates the clearance grows to stay representable. A degenerate band (`min_y == max_y`)
/// extends the ray the same clearance below the band so a surface exactly at that height is still
/// hit; the inclusive `[min_y, max_y]` filter then decides. An unbounded band (`min_y` infinite)
/// reaches [`UNREPORTED_BODY_PROBE_DEPTH_M`] below, or below the lowest body bound reported by
/// [`BodyQueryBackend::column_extent`] when that is deeper. Returns nothing when either ray end
/// leaves the finite `f32` range.
pub(crate) fn probe_body_floors(
    bodies: &dyn BodyQueryBackend,
    probe: BodyFloorProbe,
    out: &mut Vec<QueryHit>,
) {
    out.clear();
    let BodyFloorProbe {
        xz,
        min_y,
        max_y,
        min_normal_y,
        layer_mask,
        exclude_body,
        body_types,
        mode,
    } = probe;
    if !(xz[0].is_finite() && xz[1].is_finite() && max_y.is_finite()) || min_y.is_nan() || min_y > max_y {
        return;
    }
    let filter = QueryFilter {
        include_statics: false,
        include_bodies: true,
        body_types,
        layer_mask,
        exclude_static: None,
        exclude_body,
        custom: None,
        geometry: QueryGeometry::Simple,
    };
    let ray_start_y = max_y + probe_clearance(max_y);
    if !ray_start_y.is_finite() {
        return;
    }
    let ray_bottom = if min_y.is_finite() {
        if min_y < max_y {
            min_y
        } else {
            min_y - probe_clearance(min_y)
        }
    } else {
        let fixed = det_min(
            max_y - UNREPORTED_BODY_PROBE_DEPTH_M,
            -UNREPORTED_BODY_PROBE_DEPTH_M,
        );
        match bodies.column_extent(xz, &filter) {
            BodyColumnExtent::Empty => return,
            BodyColumnExtent::Unreported => fixed,
            BodyColumnExtent::LowestY(y) if y.is_finite() && y <= fixed => y - probe_clearance(y),
            BodyColumnExtent::LowestY(_) => fixed,
        }
    };
    if !ray_bottom.is_finite() {
        return;
    }
    let ray = RayInput::segment(
        Vec3::new(xz[0], ray_start_y, xz[1]),
        Vec3::new(xz[0], ray_bottom, xz[1]),
    );
    let mut raw = Vec::new();
    bodies.ray_cast(ray, &filter, mode, &mut raw);
    for hit in raw {
        if hit.started_overlapping {
            continue;
        }
        if hit.point.y < min_y || hit.point.y > max_y {
            continue;
        }
        if hit.normal.y >= min_normal_y {
            out.push(hit);
        }
    }
    sort_hits(out);
}
