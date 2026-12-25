// SPDX-License-Identifier: MPL-2.0
//! Geometry-only contact queries (ADR-16082, spec 15 "Contact queries").
//!
//! A game that applies its own collision response needs contacts without a solver response:
//! which colliders a shape touches, the manifold of each touch (points, normal, depth, feature
//! ids), where a swept shape first touches, and the signed distance to nearby colliders. These
//! queries read the world; they never move a body or change a contact.
//!
//! * [`WorldQueries::overlap_contacts`] and [`WorldQueries::collider_contacts`]: every
//!   overlapping collider with its manifolds, from the same core narrow phase the solver uses
//!   (`regia_phys_core::contact::sim::ContactSim`).
//! * [`WorldQueries::sweep_contacts`]: a shape cast with the time of impact and the manifold at
//!   impact; [`SweepOptions::all_hits`] returns every hit along the sweep in time-of-impact order.
//! * [`WorldQueries::signed_distance`]: distance to each collider within a range, negative when
//!   overlapping (the penetration depth), with the separating normal.
//! * Batch forms ([`WorldQueries::overlap_contacts_batch`], [`WorldQueries::sweep_contacts_batch`],
//!   [`WorldQueries::signed_distance_batch`]) run the narrow phase on the compute pool and return
//!   results identical to the serial calls, in input order, at any worker count.
//!
//! # Conventions
//!
//! * Normals point **from the query shape to the other collider**, unit length, world space.
//! * `separation` is negative when the shapes overlap; [`ContactPoint::depth`] is its positive
//!   part. [`ContactPoint::point`] is the midpoint between the two surfaces;
//!   [`ContactPoint::on_query`] and [`ContactPoint::on_other`] are the witness points on each
//!   surface (`on_other - on_query == normal * separation`). Contained sphere/hull witnesses are
//!   reconstructed geometrically; the solver's cached anchors are unchanged.
//! * Results are sorted by collider handle (index, then generation), then query part, other part,
//!   manifold index and point index: the same order on every machine and at every worker count.
//!
//! The queries run on the `phys_v2` backend. With the legacy `rapier` feature selected they
//! return [`ContactQueryError::Unsupported`].
//!
//! # Report-only contacts
//!
//! [`ReportOnlyRules`] marks collider pairs or collision groups whose contacts the step computes
//! and reports ([`PhysicsWorld::reported_contacts`]) but never resolves: the solver applies no
//! impulse to them. The rules act per body pair (a report-only collider suppresses the solver
//! contacts between its body and the other body). The pre-solve hook is unchanged.

use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_scene::Transform;

use crate::components::{ColliderHandle, ColliderShape};
use crate::queries::{QueryFilter, WorldQueries};
use crate::world::PhysicsWorld;

/// Most points one manifold holds.
pub const MAX_CONTACT_POINTS: usize = 4;

/// Largest contact margin a query accepts, in meters: the narrow phase keeps points this far
/// apart (its speculative distance).
pub const MAX_CONTACT_MARGIN: f32 = 0.02;

/// Default margin for the manifold at a sweep's time of impact, in meters. The surfaces touch at
/// the time of impact, so the narrow phase sees separations near zero on either side.
pub const SWEEP_CONTACT_MARGIN: f32 = 0.01;

/// Why a contact query returned no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactQueryError {
    /// The query shape could not be built, or it is not convex (a sphere, capsule, box, cylinder,
    /// cone, convex hull or a compound of those).
    InvalidShape,
    /// A pose, direction or distance is not finite or is negative.
    InvalidInput,
    /// The entity has no live collider.
    UnknownEntity,
    /// The selected backend has no contact queries (the legacy `rapier` feature).
    Unsupported,
}

impl core::fmt::Display for ContactQueryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::InvalidShape => "invalid or non-convex query shape",
            Self::InvalidInput => "non-finite or negative query input",
            Self::UnknownEntity => "entity has no live collider",
            Self::Unsupported => "contact queries need the phys_v2 backend",
        })
    }
}

impl std::error::Error for ContactQueryError {}

/// One contact point.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ContactPoint {
    /// Midpoint between the two surfaces, world space.
    pub point: Vec3,
    /// Witness point on the query shape's surface.
    pub on_query: Vec3,
    /// Witness point on the other collider's surface.
    pub on_other: Vec3,
    /// Signed gap along the manifold normal in meters: negative when overlapping.
    pub separation: f32,
    /// The narrow phase's feature id for this point (stable while the touching features stay the
    /// same; it names the features of the pair in the narrow phase's own shape order).
    pub feature_id: u32,
    /// Triangle of a mesh or height field collider this point is on.
    pub triangle_index: Option<u32>,
}

impl ContactPoint {
    /// Penetration depth: `max(0, -separation)`.
    pub fn depth(&self) -> f32 {
        (-self.separation).max(0.0)
    }
}

/// The contact manifold between the query shape and one collider: up to
/// [`MAX_CONTACT_POINTS`] points sharing one normal. A mesh or height field collider can give
/// several manifolds (one per contact region).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContactManifold {
    /// The other collider.
    pub collider: ColliderHandle,
    /// The other collider's entity.
    pub entity: Entity,
    /// Which convex part of the query shape (0 unless it is a compound).
    pub query_part: u32,
    /// Which part of the other collider (0 unless it is a compound).
    pub other_part: u32,
    /// Unit normal from the query shape to the other collider.
    pub normal: Vec3,
    point_count: u8,
    points: [ContactPoint; MAX_CONTACT_POINTS],
}

impl ContactManifold {
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn new(
        collider: ColliderHandle,
        entity: Entity,
        query_part: u32,
        other_part: u32,
        normal: Vec3,
    ) -> Self {
        Self {
            collider,
            entity,
            query_part,
            other_part,
            normal,
            point_count: 0,
            points: [ContactPoint::default(); MAX_CONTACT_POINTS],
        }
    }

    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) fn push(&mut self, point: ContactPoint) {
        let n = usize::from(self.point_count);
        if n < MAX_CONTACT_POINTS {
            self.points[n] = point;
            self.point_count += 1;
        }
    }

    /// The points.
    pub fn points(&self) -> &[ContactPoint] {
        &self.points[..usize::from(self.point_count)]
    }

    /// The smallest separation of the points (the deepest penetration when negative).
    pub fn min_separation(&self) -> f32 {
        self.points()
            .iter()
            .map(|p| p.separation)
            .fold(f32::INFINITY, f32::min)
    }
}

/// Options of [`WorldQueries::overlap_contacts`] and [`WorldQueries::collider_contacts`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContactQueryOptions {
    /// Keep points whose separation is at most this (meters, clamped to
    /// `0..=`[`MAX_CONTACT_MARGIN`]). `0` reports touching and overlapping points only.
    pub margin: f32,
}

impl Default for ContactQueryOptions {
    fn default() -> Self {
        Self { margin: 0.0 }
    }
}

/// Options of [`WorldQueries::sweep_contacts`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SweepOptions {
    /// Report every collider hit along the sweep in time-of-impact order, not only the first.
    pub all_hits: bool,
    /// Margin for the manifold at the time of impact (meters, clamped to
    /// `0..=`[`MAX_CONTACT_MARGIN`]).
    pub contact_margin: f32,
}

impl Default for SweepOptions {
    fn default() -> Self {
        Self {
            all_hits: false,
            contact_margin: SWEEP_CONTACT_MARGIN,
        }
    }
}

/// One hit of a sweep.
#[derive(Debug, Clone, PartialEq)]
pub struct SweepContact {
    /// The collider hit.
    pub collider: ColliderHandle,
    /// Its entity.
    pub entity: Entity,
    /// Distance travelled to the first touch, in meters (the direction is normalized). `0` when
    /// the shape starts overlapping.
    pub toi: f32,
    /// Unit normal at impact, from the query shape to the collider.
    pub normal: Vec3,
    /// Witness point on the query shape at impact.
    pub on_query: Vec3,
    /// Witness point on the collider at impact.
    pub on_other: Vec3,
    /// The narrow-phase manifolds with the shape at its impact pose (separations near zero). Can
    /// be empty when the touch is a grazing one the manifold margin does not reach.
    pub manifolds: Vec<ContactManifold>,
}

/// The signed distance from the query shape to one collider.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SignedDistance {
    /// The collider.
    pub collider: ColliderHandle,
    /// Its entity.
    pub entity: Entity,
    /// Distance between the surfaces in meters; negative is the penetration depth.
    pub distance: f32,
    /// Unit separating normal, from the query shape to the collider. Moving the query shape by
    /// `-normal * (-distance)` separates an overlapping pair.
    pub normal: Vec3,
    /// Closest (or deepest) point on the query shape.
    pub on_query: Vec3,
    /// Closest (or deepest) point on the collider.
    pub on_other: Vec3,
}

/// One query shape of a batch overlap or signed-distance call.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapeAtPose {
    /// The shape.
    pub shape: ColliderShape,
    /// Its pose.
    pub pose: Transform,
}

/// One borrowed contact query with an independent filter.
pub struct ContactBatchQuery<'a> {
    /// Convex shape or compound of convex shapes.
    pub shape: &'a ColliderShape,
    /// World-space pose.
    pub pose: Transform,
    /// This query's collision filter. Predicates run serially before parallel geometry work.
    pub filter: QueryFilter<'a>,
}

/// Reusable contacts and per-query ranges for [`WorldQueries::overlap_contacts_batch_into`].
///
/// Geometry conversions and candidate buffers are retained. Warm up with the largest expected
/// workload; capacity growth, changed geometry and executor scheduling can allocate.
#[derive(Default)]
pub struct ContactBatch {
    pub(crate) contacts: Vec<ContactManifold>,
    pub(crate) ranges: Vec<Result<core::ops::Range<usize>, ContactQueryError>>,
    pub(crate) core: regia_phys_core::query::contacts::ContactBatch,
    #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
    pub(crate) work: crate::backend::phys_v2_contacts::BatchWork,
}
impl ContactBatch {
    /// All successful contacts in query order.
    pub fn contacts(&self) -> &[ContactManifold] {
        &self.contacts
    }
    /// Per-query ranges or errors in query order.
    pub fn ranges(&self) -> &[Result<core::ops::Range<usize>, ContactQueryError>] {
        &self.ranges
    }
    /// One query's answer, or `None` for an index outside the batch.
    pub fn query(&self, index: usize) -> Option<Result<&[ContactManifold], ContactQueryError>> {
        self.ranges
            .get(index)
            .map(|r| r.as_ref().map(|r| &self.contacts[r.clone()]).map_err(|e| *e))
    }
}

/// One sweep of a batch sweep call.
#[derive(Debug, Clone, PartialEq)]
pub struct SweepInput {
    /// The shape.
    pub shape: ColliderShape,
    /// Its start pose.
    pub from: Transform,
    /// Direction of travel (normalized by the call).
    pub direction: Vec3,
    /// Longest travel, in meters.
    pub max_distance: f32,
}

/// A contact between two report-only colliders, or a report-only collider and another
/// ([`PhysicsWorld::reported_contacts`]). Side A is the collider with the lower handle; the
/// manifold's `collider` is side B and its normal points from A to B.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReportedContact {
    /// Side A: the lower collider handle of the pair.
    pub collider_a: ColliderHandle,
    /// Side A's entity.
    pub entity_a: Entity,
    /// The manifold, with side B as its collider and witness `on_query` points on side A.
    pub manifold: ContactManifold,
}

/// Which contacts the step reports without resolving (ADR-16082).
///
/// A pair is report-only when it is listed, or when either collider's collision-group
/// memberships intersect [`ReportOnlyRules::groups`]. The step computes the manifolds of every
/// report-only pair from the poses at the start of the step, stores them in
/// [`PhysicsWorld::reported_contacts`], and keeps the solver from creating contacts between the
/// two bodies. Rules act per body pair: two bodies with any report-only collider pair between
/// them get no solver contact at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReportOnlyRules {
    /// Listed collider pairs as `(index, generation)` keys, lower handle first.
    pairs: std::collections::BTreeSet<((u32, u32), (u32, u32))>,
    /// Collision-group membership bits whose colliders are report-only with everything. With a
    /// `PhysicsLayers` table, bit `i` is collision layer id `i`; without one every collider is a
    /// member of every group, so any non-zero mask makes every pair report-only.
    pub groups: u32,
}

impl ReportOnlyRules {
    /// Marks the pair `a`–`b` report-only.
    pub fn add_pair(&mut self, a: ColliderHandle, b: ColliderHandle) {
        self.pairs.insert(ordered(a, b));
    }

    /// Unmarks the pair `a`–`b`.
    pub fn remove_pair(&mut self, a: ColliderHandle, b: ColliderHandle) {
        self.pairs.remove(&ordered(a, b));
    }

    /// Whether the pair `a`–`b` is listed.
    pub fn has_pair(&self, a: ColliderHandle, b: ColliderHandle) -> bool {
        self.pairs.contains(&ordered(a, b))
    }

    /// The listed pairs, lower handle first, in handle order.
    pub fn pairs(&self) -> impl Iterator<Item = (ColliderHandle, ColliderHandle)> + '_ {
        self.pairs.iter().map(|&(a, b)| (from_key(a), from_key(b)))
    }

    /// Whether no pair is listed and no group is set.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty() && self.groups == 0
    }

    /// Whether the pair is report-only given each collider's collision-group memberships.
    pub fn applies(&self, a: ColliderHandle, a_groups: u32, b: ColliderHandle, b_groups: u32) -> bool {
        (self.groups & (a_groups | b_groups)) != 0 || self.has_pair(a, b)
    }
}

fn ordered(a: ColliderHandle, b: ColliderHandle) -> ((u32, u32), (u32, u32)) {
    let (ka, kb) = (handle_key(a), handle_key(b));
    if ka <= kb { (ka, kb) } else { (kb, ka) }
}

fn from_key(k: (u32, u32)) -> ColliderHandle {
    ColliderHandle {
        raw: k.0,
        generation: k.1,
    }
}

/// The sort key of a collider handle: index, then generation.
pub(crate) fn handle_key(h: ColliderHandle) -> (u32, u32) {
    (h.raw, h.generation)
}

/// Default number of query shapes per compute-pool task in the batch forms.
pub(crate) const BATCH_CHUNK: usize = 16;

#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
pub(crate) fn valid_transform(pose: &Transform) -> bool {
    pose.translation.is_finite() && pose.rotation.is_finite()
}

fn clamp_margin(margin: f32) -> f32 {
    if margin.is_nan() {
        0.0
    } else {
        margin.clamp(0.0, MAX_CONTACT_MARGIN)
    }
}

/// A validated query: shape, pose `(translation, rotation)`.
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
pub(crate) type PoseParts = (Vec3, regia_core::math::Quat);

impl WorldQueries<'_> {
    /// Every collider overlapping `shape` at `pose`, with its contact manifolds, sorted by
    /// collider handle then part, manifold and point index.
    ///
    /// The manifolds come from the same core narrow phase the solver uses. A mesh or height field
    /// collider can contribute several manifolds. The query shape must be convex.
    ///
    /// # Errors
    ///
    /// [`ContactQueryError::InvalidShape`] for a non-convex or invalid shape,
    /// [`ContactQueryError::InvalidInput`] for a non-finite pose, and
    /// [`ContactQueryError::Unsupported`] on the legacy `rapier` backend.
    pub fn overlap_contacts(
        &self,
        shape: &ColliderShape,
        pose: Transform,
        options: ContactQueryOptions,
        filter: QueryFilter<'_>,
    ) -> Result<Vec<ContactManifold>, ContactQueryError> {
        let _span = tracing::trace_span!("physics.overlap_contacts").entered();
        let one = [ShapeAtPose {
            shape: shape.clone(),
            pose,
        }];
        let mut out = self.overlap_contacts_batch_chunked(&one, options, filter, usize::MAX);
        out.pop().unwrap_or(Err(ContactQueryError::Unsupported))
    }

    /// The contact manifolds of the collider on `entity` against every other collider, as if its
    /// own shape at its current pose were the query shape. Colliders on the same body are skipped.
    /// Sorted like [`Self::overlap_contacts`]; the normal points away from `entity`'s collider.
    ///
    /// # Errors
    ///
    /// [`ContactQueryError::UnknownEntity`] when `entity` has no live collider, and
    /// [`ContactQueryError::Unsupported`] on the legacy `rapier` backend.
    pub fn collider_contacts(
        &self,
        entity: Entity,
        options: ContactQueryOptions,
        filter: QueryFilter<'_>,
    ) -> Result<Vec<ContactManifold>, ContactQueryError> {
        let _span = tracing::trace_span!("physics.collider_contacts").entered();
        let margin = clamp_margin(options.margin);
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let Some(handle) = self.world.collider_handle_of(entity) else {
                return Err(ContactQueryError::UnknownEntity);
            };
            let mut out = self.with_scope(&filter, |scope| {
                crate::backend::phys_v2_contacts::collider_contacts(self.world, scope, handle, margin)
            })?;
            sort_manifolds(&mut out);
            Ok(out)
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let _ = (entity, margin, filter);
            Err(ContactQueryError::Unsupported)
        }
    }

    /// Replaces caller-owned contact storage with one answer per query, using per-query filters.
    ///
    /// Fixed chunks and index-order merging match single calls at every worker count. Pass
    /// `ComputeExecutor` for the compute pool or `SerialExecutor` for allocation-free scheduling.
    pub fn overlap_contacts_batch_into(
        &self,
        queries: &[ContactBatchQuery<'_>],
        options: ContactQueryOptions,
        executor: &dyn regia_phys_core::TaskExecutor,
        out: &mut ContactBatch,
    ) {
        let _span =
            tracing::trace_span!("physics.overlap_contacts_batch_into", count = queries.len()).entered();
        let margin = clamp_margin(options.margin);
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        crate::backend::phys_v2_contacts::overlap_reusable(self, queries, margin, executor, out);
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let _ = (margin, executor, &out.core);
            out.contacts.clear();
            out.ranges.clear();
            out.ranges
                .extend(queries.iter().map(|_| Err(ContactQueryError::Unsupported)));
        }
    }

    /// Batch [`Self::overlap_contacts`]: one result per input, in input order. The narrow phase
    /// runs on the compute pool; the results are identical to calling the single form for each
    /// input, at any worker count.
    pub fn overlap_contacts_batch(
        &self,
        queries: &[ShapeAtPose],
        options: ContactQueryOptions,
        filter: QueryFilter<'_>,
    ) -> Vec<Result<Vec<ContactManifold>, ContactQueryError>> {
        let _span = tracing::trace_span!("physics.overlap_contacts_batch", n = queries.len()).entered();
        self.overlap_contacts_batch_chunked(queries, options, filter, BATCH_CHUNK)
    }

    /// Compatibility entry point: `chunk >= queries.len()` runs inline; other values use fixed
    /// 16-query chunks on the compute pool.
    #[doc(hidden)]
    pub fn overlap_contacts_batch_chunked(
        &self,
        queries: &[ShapeAtPose],
        options: ContactQueryOptions,
        filter: QueryFilter<'_>,
        chunk: usize,
    ) -> Vec<Result<Vec<ContactManifold>, ContactQueryError>> {
        let inputs: Vec<ContactBatchQuery<'_>> = queries
            .iter()
            .map(|q| ContactBatchQuery {
                shape: &q.shape,
                pose: q.pose,
                filter: QueryFilter::new(),
            })
            .collect();
        let mut out = ContactBatch::default();
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        crate::backend::phys_v2_contacts::overlap_reusable_shared(
            self,
            &inputs,
            &filter,
            clamp_margin(options.margin),
            if chunk >= queries.len() {
                &regia_phys_core::SerialExecutor
            } else {
                &crate::query_batch::ComputeExecutor
            },
            &mut out,
        );
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let _ = (filter, chunk);
            self.overlap_contacts_batch_into(&inputs, options, &regia_phys_core::SerialExecutor, &mut out);
        }
        (0..queries.len())
            .map(|i| {
                out.query(i)
                    .unwrap_or(Err(ContactQueryError::Unsupported))
                    .map(<[ContactManifold]>::to_vec)
            })
            .collect()
    }

    /// Sweeps `shape` from `from` along `direction` (normalized by the call) up to
    /// `max_distance` meters and returns the first hit with its time of impact and the manifold
    /// at impact, or with [`SweepOptions::all_hits`] every hit in time-of-impact order (ties by
    /// collider handle). An empty list is a miss.
    ///
    /// # Errors
    ///
    /// As [`Self::overlap_contacts`]; a zero or non-finite direction or a negative distance is
    /// [`ContactQueryError::InvalidInput`].
    pub fn sweep_contacts(
        &self,
        shape: &ColliderShape,
        from: Transform,
        direction: Vec3,
        max_distance: f32,
        options: SweepOptions,
        filter: QueryFilter<'_>,
    ) -> Result<Vec<SweepContact>, ContactQueryError> {
        let _span = tracing::trace_span!("physics.sweep_contacts").entered();
        let one = [SweepInput {
            shape: shape.clone(),
            from,
            direction,
            max_distance,
        }];
        let mut out = self.sweep_contacts_batch_chunked(&one, options, filter, usize::MAX);
        out.pop().unwrap_or(Err(ContactQueryError::Unsupported))
    }

    /// Batch [`Self::sweep_contacts`]: one result per input, in input order, identical to the
    /// single form at any worker count.
    pub fn sweep_contacts_batch(
        &self,
        sweeps: &[SweepInput],
        options: SweepOptions,
        filter: QueryFilter<'_>,
    ) -> Vec<Result<Vec<SweepContact>, ContactQueryError>> {
        let _span = tracing::trace_span!("physics.sweep_contacts_batch", n = sweeps.len()).entered();
        self.sweep_contacts_batch_chunked(sweeps, options, filter, BATCH_CHUNK)
    }

    /// [`Self::sweep_contacts_batch`] with an explicit task size (`usize::MAX` runs inline).
    #[doc(hidden)]
    pub fn sweep_contacts_batch_chunked(
        &self,
        sweeps: &[SweepInput],
        options: SweepOptions,
        filter: QueryFilter<'_>,
        chunk: usize,
    ) -> Vec<Result<Vec<SweepContact>, ContactQueryError>> {
        let margin = clamp_margin(options.contact_margin);
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let inputs: Vec<Option<(&ColliderShape, PoseParts, Vec3, f32)>> = sweeps
                .iter()
                .map(|s| {
                    let dir = s.direction.normalize_or_zero();
                    let ok = valid_transform(&s.from)
                        && s.direction.is_finite()
                        && dir != Vec3::ZERO
                        && !s.max_distance.is_nan()
                        && s.max_distance >= 0.0;
                    ok.then_some((
                        &s.shape,
                        (s.from.translation, s.from.rotation),
                        dir,
                        s.max_distance,
                    ))
                })
                .collect();
            let mut results = self.with_scope(&filter, |scope| {
                crate::backend::phys_v2_contacts::sweep_batch(
                    self.world,
                    scope,
                    &inputs,
                    options.all_hits,
                    margin,
                    chunk,
                )
            });
            for hits in results.iter_mut().flatten() {
                for hit in hits.iter_mut() {
                    sort_manifolds(&mut hit.manifolds);
                }
            }
            results
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let _ = (margin, filter, chunk);
            sweeps
                .iter()
                .map(|_| Err(ContactQueryError::Unsupported))
                .collect()
        }
    }

    /// The signed distance from `shape` at `pose` to every collider within `max_distance`
    /// meters, sorted by collider handle. Overlapping colliders report a negative distance (the
    /// penetration depth) with the normal that separates them.
    ///
    /// # Errors
    ///
    /// As [`Self::overlap_contacts`]; a negative or NaN `max_distance` is
    /// [`ContactQueryError::InvalidInput`].
    pub fn signed_distance(
        &self,
        shape: &ColliderShape,
        pose: Transform,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Result<Vec<SignedDistance>, ContactQueryError> {
        let _span = tracing::trace_span!("physics.signed_distance").entered();
        let one = [ShapeAtPose {
            shape: shape.clone(),
            pose,
        }];
        let mut out = self.signed_distance_batch_chunked(&one, max_distance, filter, usize::MAX);
        out.pop().unwrap_or(Err(ContactQueryError::Unsupported))
    }

    /// The nearest entry of [`Self::signed_distance`] (smallest distance, ties by collider
    /// handle), or `None` when nothing is within `max_distance`.
    ///
    /// # Errors
    ///
    /// As [`Self::signed_distance`].
    pub fn closest_signed_distance(
        &self,
        shape: &ColliderShape,
        pose: Transform,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Result<Option<SignedDistance>, ContactQueryError> {
        let all = self.signed_distance(shape, pose, max_distance, filter)?;
        Ok(all.into_iter().min_by(|a, b| {
            a.distance
                .total_cmp(&b.distance)
                .then_with(|| handle_key(a.collider).cmp(&handle_key(b.collider)))
        }))
    }

    /// Batch [`Self::signed_distance`]: one result per input, in input order, identical to the
    /// single form at any worker count.
    pub fn signed_distance_batch(
        &self,
        queries: &[ShapeAtPose],
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Vec<Result<Vec<SignedDistance>, ContactQueryError>> {
        let _span = tracing::trace_span!("physics.signed_distance_batch", n = queries.len()).entered();
        self.signed_distance_batch_chunked(queries, max_distance, filter, BATCH_CHUNK)
    }

    /// [`Self::signed_distance_batch`] with an explicit task size (`usize::MAX` runs inline).
    #[doc(hidden)]
    pub fn signed_distance_batch_chunked(
        &self,
        queries: &[ShapeAtPose],
        max_distance: f32,
        filter: QueryFilter<'_>,
        chunk: usize,
    ) -> Vec<Result<Vec<SignedDistance>, ContactQueryError>> {
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            let range_ok = !max_distance.is_nan() && max_distance >= 0.0 && max_distance.is_finite();
            let inputs: Vec<Option<(&ColliderShape, PoseParts)>> = queries
                .iter()
                .map(|q| {
                    (range_ok && valid_transform(&q.pose))
                        .then_some((&q.shape, (q.pose.translation, q.pose.rotation)))
                })
                .collect();
            self.with_scope(&filter, |scope| {
                crate::backend::phys_v2_contacts::distance_batch(
                    self.world,
                    scope,
                    &inputs,
                    max_distance,
                    chunk,
                )
            })
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let _ = (max_distance, filter, chunk);
            queries
                .iter()
                .map(|_| Err(ContactQueryError::Unsupported))
                .collect()
        }
    }
}

/// Sorts manifolds by collider handle, then query part and other part, keeping the narrow
/// phase's manifold order within one part pair (a stable sort).
#[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
pub(crate) fn sort_manifolds(manifolds: &mut [ContactManifold]) {
    manifolds.sort_by_key(|m| (handle_key(m.collider), m.query_part, m.other_part));
}

impl PhysicsWorld {
    /// The collider of `entity`, for [`ReportOnlyRules::add_pair`] and for matching query results.
    pub fn collider_of(&self, entity: Entity) -> Option<ColliderHandle> {
        self.collider_handle_of(entity).map(ColliderHandle::from_rapier)
    }

    /// The entity that owns the collider `handle`, the inverse of [`PhysicsWorld::collider_of`].
    pub fn entity_of(&self, handle: ColliderHandle) -> Option<Entity> {
        self.entity_of_collider(rapier3d::geometry::ColliderHandle::from_raw_parts(
            handle.raw,
            handle.generation,
        ))
    }

    /// The report-only rules ([`ReportOnlyRules`]).
    pub fn report_only_rules(&self) -> &ReportOnlyRules {
        &self.report_only
    }

    /// Replaces the report-only rules. The next step rebuilds its contact pairs so the new rules
    /// apply to contacts that already exist.
    pub fn set_report_only_rules(&mut self, rules: ReportOnlyRules) {
        if rules != self.report_only {
            self.report_only = rules;
            self.report_only_generation = self.report_only_generation.wrapping_add(1);
        }
    }

    /// The report-only contacts of the last step, computed from the poses at the start of that
    /// step, before the solver ran. Sorted by side A's handle, then side B's, then part,
    /// manifold and point index. Empty on the legacy `rapier` backend.
    pub fn reported_contacts(&self) -> &[ReportedContact] {
        &self.reported_contacts
    }

    /// Computes the report-only contacts for the current poses now (the list the next step
    /// would report), with points up to `margin` meters apart (clamped like
    /// [`ContactQueryOptions::margin`]).
    pub fn compute_report_only_contacts(&self, margin: f32) -> Vec<ReportedContact> {
        let _span = tracing::trace_span!("physics.report_only_contacts").entered();
        #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
        {
            if self.report_only.is_empty() {
                return Vec::new();
            }
            crate::backend::phys_v2_contacts::report_only_contacts(self, clamp_margin(margin))
        }
        #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
        {
            let _ = margin;
            Vec::new()
        }
    }
}
