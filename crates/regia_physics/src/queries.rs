// SPDX-License-Identifier: MPL-2.0
//! Spatial queries (specs/15 § 3): raycast, shape cast, overlap, closest point — as a
//! [`SystemParam`] so systems (and `ScriptCtx`-style helpers) can run them against the live
//! world.
//!
//! Every query takes a [`QueryFilter`] with the spec's fields: layers (a layer mask plus the
//! "belongs to" layer that selects the query-matrix row), excluded entities, sensor exclusion
//! and an entity predicate. Results carry the owning `Entity`, the hit point, normal and
//! distance/toi.
//!
//! The queries run through the backend seam (the crate-private `backend::QueryOps`); this module validates
//! inputs, turns the filter into a backend scope and orders multi-hit results.
//!
//! Provenance: rapier `QueryPipeline` public API (Apache-2.0) — this module is a mapping layer.

use regia_core::math::Vec3;
use regia_ecs::ecs::system::SystemParam;
use regia_ecs::prelude::*;
use regia_scene::Transform;

use crate::backend::{QueryOps, QueryScope, ShapeQuery};
use crate::components::{ColliderShape, CollisionLayer};
use crate::layers::PhysicsLayers;
use crate::query_batch::{BatchOptions, OverlapQuery, RayQuery, ShapeCastQuery};
use crate::recorder::{CaptureInbox, QueryHit, QueryRecord, RecordedQueryKind};
use crate::world::PhysicsWorld;

/// One ray hit (ADR-16908).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RayHit {
    /// The entity whose collider was hit.
    pub entity: Entity,
    /// World-space hit point.
    pub point: Vec3,
    /// World-space surface normal at the hit.
    pub normal: Vec3,
    /// Distance along the (normalized) ray.
    pub distance: f32,
}

/// Deprecated alias for [`RayHit`] (ADR-16908).
#[deprecated(since = "0.9.6", note = "use `RayHit` (ADR-16908)")]
pub type RaycastHit = RayHit;

/// One shape-cast hit (ADR-16908).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShapeHit {
    /// The entity whose collider was hit.
    pub entity: Entity,
    /// World-space hit point on the collider.
    pub point: Vec3,
    /// World-space surface normal on the collider.
    pub normal: Vec3,
    /// Time of impact along the cast. The call normalizes `direction`, so this is always a
    /// distance in metres.
    pub time_of_impact: f32,
}

/// Deprecated alias for [`ShapeHit`] (ADR-16908).
#[deprecated(since = "0.9.6", note = "use `ShapeHit` (ADR-16908)")]
pub type ShapeCastHitInfo = ShapeHit;

/// A `closest_point` result.
///
/// `normal` and `distance` describe the collider's surface nearest to the query point `q`
/// (ADR-7233): the nearest surface point is always `q - normal * distance`, whether `q` is
/// outside (distance > 0) or inside (distance < 0, the penetration depth).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClosestPointResult {
    /// The entity whose collider is closest.
    pub entity: Entity,
    /// The closest point of that collider's solid (world space): the nearest surface point when
    /// the query point is outside, the query point itself when it is inside.
    pub point: Vec3,
    /// Whether the query point was inside the shape (or on its boundary).
    pub is_inside: bool,
    /// The outward unit surface normal at the nearest surface point (world space). On the
    /// surface itself it is the normal of the feature there (a face's normal).
    pub normal: Vec3,
    /// The signed distance from the query point to the collider's surface, in meters: positive
    /// outside, negative inside, zero on the surface.
    pub distance: f32,
}

/// Whether a (normalised) ray is castable: finite origin, a non-zero direction and a distance that
/// is neither NaN nor negative. Anything else is a miss, not a rapier panic or a bogus hit.
fn valid_ray(origin: Vec3, dir: Vec3, max_distance: f32) -> bool {
    origin.is_finite() && dir != Vec3::ZERO && !max_distance.is_nan() && max_distance >= 0.0
}

/// Whether a query pose is finite.
fn valid_pose(pose: &Transform) -> bool {
    pose.translation.is_finite() && pose.rotation.is_finite()
}

/// Which shape of a collider a query tests (ADR-14719).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QueryGeometry {
    /// Every collider's `shape` (the shape the simulation uses).
    #[default]
    Simple,
    /// A collider's `query_shape` where it has one, else its `shape`.
    Complex,
}

/// Which colliders a query may hit (specs/15 § 3 `QueryFilter`).
///
/// `layers` is a bitmask of target layer indices; `from_layer` additionally intersects it with
/// the query matrix row of that layer (a query "belonging to" a layer only sees what the
/// config allows).
#[derive(Default)]
pub struct QueryFilter<'a> {
    from_layer: Option<CollisionLayer>,
    layer_mask: Option<u32>,
    exclude_sensors: bool,
    exclude_entities: &'a [Entity],
    #[allow(clippy::type_complexity)]
    predicate: Option<&'a dyn Fn(Entity) -> bool>,
    geometry: QueryGeometry,
}

impl<'a> QueryFilter<'a> {
    /// Everything is hitable.
    pub const fn new() -> Self {
        Self {
            from_layer: None,
            layer_mask: None,
            exclude_sensors: false,
            exclude_entities: &[],
            predicate: None,
            geometry: QueryGeometry::Simple,
        }
    }

    /// Which shape of each collider to test ([`QueryGeometry`], default `Simple`).
    pub fn geometry(mut self, geometry: QueryGeometry) -> Self {
        self.geometry = geometry;
        self
    }

    /// Whether this filter tests complex query shapes: a hit on an entity whose collider has a
    /// `query_shape` was answered by that shape exactly when this is `true`
    /// ([`PhysicsWorld::has_query_shape`]).
    pub fn is_complex(&self) -> bool {
        self.geometry == QueryGeometry::Complex
    }

    /// The query belongs to this layer (selects a query-matrix row).
    pub fn from_layer(mut self, layer: CollisionLayer) -> Self {
        self.from_layer = Some(layer);
        self
    }

    /// Only hit colliders on these layers (bitmask `1 << layer_index`).
    pub fn layers(mut self, mask: u32) -> Self {
        self.layer_mask = Some(mask);
        self
    }

    /// Skip sensor colliders.
    pub fn exclude_sensors(mut self) -> Self {
        self.exclude_sensors = true;
        self
    }

    /// Never hit colliders owned by these entities.
    pub fn exclude_entities(mut self, entities: &'a [Entity]) -> Self {
        self.exclude_entities = entities;
        self
    }

    /// Only hit entities for which the predicate returns `true`.
    pub fn predicate(mut self, predicate: &'a dyn Fn(Entity) -> bool) -> Self {
        self.predicate = Some(predicate);
        self
    }

    /// The layer mask this filter records. An unset mask records as every layer.
    pub(crate) fn recorded_mask(&self) -> u32 {
        self.layer_mask.unwrap_or(u32::MAX)
    }
}

/// Physics scene queries against the live [`PhysicsWorld`] (specs/15 § 3).
///
/// A thin [`SystemParam`] wrapper over [`WorldQueries`], which holds the same two
/// resources directly — tooling that already owns a `&World` (the agent protocol's
/// `physics.*` handlers) builds [`WorldQueries`] without a system.
///
/// # Example
///
/// ```
/// use std::time::Duration;
/// use regia_app::prelude::*;
/// use regia_core::math::Vec3;
/// use regia_physics::{Collider, ColliderShape, PhysicsPlugin, PhysicsQuery, PhysicsStep, QueryFilter, RigidBody};
///
/// let mut app = App::new();
/// app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(1.0 / 60.0)));
/// let mut fixed = FixedTime::default();
/// fixed.hz = 60.0;
/// app.insert_resource(fixed);
/// app.add_plugins(PhysicsPlugin);
/// // A static ground plate whose top face sits at y = 0.
/// app.world_mut().spawn((
///     regia_scene::Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
///     RigidBody::static_body(),
///     Collider {
///         shape: ColliderShape::Box {
///             half_extents: Vec3::new(5.0, 0.5, 5.0),
///         },
///         ..Collider::default()
///     },
/// ));
///
/// // `PhysicsQuery` is a `SystemParam`: run the query from inside a system.
/// let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
/// let out = slot.clone();
/// // Order the query `.after(PhysicsStep)` so it never sees a half-synced world.
/// app.add_systems(
///     FixedUpdate,
///     (move |queries: PhysicsQuery| {
///         *out.lock().unwrap_or_else(|p| p.into_inner()) = queries
///             .raycast(Vec3::new(0.0, 10.0, 0.0), Vec3::NEG_Y, 20.0, QueryFilter::new())
///             .map(|hit| hit.distance);
///     })
///     .after(PhysicsStep),
/// );
/// for _ in 0..6 {
///     app.update(); // sync the collider into the rapier world, then step
/// }
///
/// let distance = slot.lock().unwrap_or_else(|p| p.into_inner()).expect("the ray hit");
/// assert!((distance - 10.0).abs() < 1e-3, "top face is 10 m below: {distance}");
/// ```
#[derive(SystemParam)]
pub struct PhysicsQuery<'w> {
    /// The rapier world.
    world: Res<'w, PhysicsWorld>,
    /// The layer table (absent → every layer interacts).
    layers: Option<Res<'w, PhysicsLayers>>,
    /// Present when the recorder plugin is installed. Absent, queries are not recorded.
    inbox: Option<Res<'w, CaptureInbox>>,
}

impl PhysicsQuery<'_> {
    /// Casts a ray; returns the closest hit (or `None`).
    ///
    /// `direction` is normalized by the call. A ray that starts inside a shape reports the
    /// first surface it crosses, never its own origin ([`WorldQueries::raycast`]).
    pub fn raycast(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Option<RayHit> {
        let mask = filter.recorded_mask();
        let hit = self.queries().raycast(origin, direction, max_distance, filter);
        self.note_query(
            RecordedQueryKind::Ray,
            origin,
            direction,
            max_distance,
            mask,
            || match hit {
                Some(hit) => vec![hit_of(hit.entity, hit.point, hit.normal, hit.distance)],
                None => Vec::new(),
            },
        );
        hit
    }

    /// The velocity of a hit entity's collider at `point` ([`WorldQueries::point_velocity`]).
    pub fn point_velocity(&self, entity: Entity, point: Vec3) -> Vec3 {
        self.queries().point_velocity(entity, point)
    }

    /// Casts a ray; returns every hit, sorted by distance.
    pub fn raycast_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Vec<RayHit> {
        let mask = filter.recorded_mask();
        let hits = self
            .queries()
            .raycast_all(origin, direction, max_distance, filter);
        self.note_query(
            RecordedQueryKind::Ray,
            origin,
            direction,
            max_distance,
            mask,
            || {
                hits.iter()
                    .map(|hit| hit_of(hit.entity, hit.point, hit.normal, hit.distance))
                    .collect()
            },
        );
        hits
    }

    /// Casts `shape` from `from` along `direction` (up to `max_distance` metres).
    pub fn shapecast(
        &self,
        shape: &ColliderShape,
        from: Transform,
        direction: Vec3,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Option<ShapeHit> {
        let mask = filter.recorded_mask();
        let hit = self
            .queries()
            .shapecast(shape, from, direction, max_distance, filter);
        self.note_query(
            RecordedQueryKind::ShapeCast,
            from.translation,
            direction,
            max_distance,
            mask,
            || match hit {
                Some(hit) => vec![hit_of(hit.entity, hit.point, hit.normal, hit.time_of_impact)],
                None => Vec::new(),
            },
        );
        hit
    }

    /// Every entity whose collider intersects `shape` at `pose`, in collider-handle order
    /// (the same order every run, whatever the thread count; ADR-1347).
    pub fn overlap(&self, shape: &ColliderShape, pose: Transform, filter: QueryFilter<'_>) -> Vec<Entity> {
        let mask = filter.recorded_mask();
        let entities = self.queries().overlap(shape, pose, filter);
        let origin = pose.translation;
        self.note_query(RecordedQueryKind::Overlap, origin, Vec3::ZERO, 0.0, mask, || {
            entities
                .iter()
                .map(|entity| hit_of(*entity, origin, Vec3::ZERO, 0.0))
                .collect()
        });
        entities
    }

    /// Casts every ray and returns the closest hit of each, in the order of `rays`
    /// ([`WorldQueries::raycast_batch`]).
    pub fn raycast_batch(&self, rays: &[RayQuery], options: &BatchOptions<'_>) -> Vec<Option<RayHit>> {
        let hits = self.queries().raycast_batch(rays, options);
        if self.records_queries() {
            for (ray, hit) in rays.iter().zip(&hits) {
                self.note_query(
                    RecordedQueryKind::Ray,
                    ray.origin,
                    ray.direction,
                    ray.max_distance,
                    options.recorded_mask(),
                    || {
                        hit.iter()
                            .map(|hit| hit_of(hit.entity, hit.point, hit.normal, hit.distance))
                            .collect()
                    },
                );
            }
        }
        hits
    }

    /// Casts an ordered ray batch into reusable storage, then records queries in input order
    /// when capture is armed. See [`WorldQueries::raycast_batch_ordered`] for filters and workers.
    pub fn raycast_batch_ordered(
        &self,
        rays: &[RayQuery],
        options: &BatchOptions<'_>,
        executor: regia_detsim::par::OrderedPar<'_>,
        output: &mut crate::OrderedRayBatch,
    ) {
        self.queries()
            .raycast_batch_ordered(rays, options, executor, output);
        if self.records_queries() {
            for (ray, hit) in rays.iter().zip(output.hits()) {
                self.note_query(
                    RecordedQueryKind::Ray,
                    ray.origin,
                    ray.direction,
                    ray.max_distance,
                    options.recorded_mask(),
                    || {
                        hit.iter()
                            .map(|hit| hit_of(hit.entity, hit.point, hit.normal, hit.distance))
                            .collect()
                    },
                );
            }
        }
    }

    /// Casts an ordered occlusion ray batch into reusable boolean storage, matching
    /// [`Self::raycast_batch_ordered`]'s `hit.is_some()` bit for bit while early-outing on the
    /// first hit past `INSIDE_START` (ADR-17294). When capture is armed, falls back to recording
    /// full hits in input order.
    pub fn raycast_any_batch_ordered(
        &self,
        rays: &[RayQuery],
        options: &BatchOptions<'_>,
        executor: regia_detsim::par::OrderedPar<'_>,
        output: &mut crate::OrderedOcclusionBatch,
    ) {
        if self.records_queries() {
            let mut full = crate::OrderedRayBatch::new();
            self.raycast_batch_ordered(rays, options, executor, &mut full);
            output.set_from_hits(full.hits(), full.fp_log());
        } else {
            self.queries()
                .raycast_any_batch_ordered(rays, options, executor, output);
        }
    }

    /// Sweeps every shape and returns the first hit of each, in the order of `casts`
    /// ([`WorldQueries::shapecast_batch`]).
    pub fn shapecast_batch(
        &self,
        casts: &[ShapeCastQuery<'_>],
        options: &BatchOptions<'_>,
    ) -> Vec<Option<ShapeHit>> {
        let hits = self.queries().shapecast_batch(casts, options);
        if self.records_queries() {
            for (cast, hit) in casts.iter().zip(&hits) {
                self.note_query(
                    RecordedQueryKind::ShapeCast,
                    cast.from.translation,
                    cast.direction,
                    cast.max_distance,
                    options.recorded_mask(),
                    || {
                        hit.iter()
                            .map(|hit| hit_of(hit.entity, hit.point, hit.normal, hit.time_of_impact))
                            .collect()
                    },
                );
            }
        }
        hits
    }

    /// Tests every shape and returns the entities each one intersects, in the order of `tests`
    /// ([`WorldQueries::overlap_batch`]).
    pub fn overlap_batch(&self, tests: &[OverlapQuery<'_>], options: &BatchOptions<'_>) -> Vec<Vec<Entity>> {
        let found = self.queries().overlap_batch(tests, options);
        if self.records_queries() {
            for (test, entities) in tests.iter().zip(&found) {
                let origin = test.pose.translation;
                self.note_query(
                    RecordedQueryKind::Overlap,
                    origin,
                    Vec3::ZERO,
                    0.0,
                    options.recorded_mask(),
                    || {
                        entities
                            .iter()
                            .map(|entity| hit_of(*entity, origin, Vec3::ZERO, 0.0))
                            .collect()
                    },
                );
            }
        }
        found
    }

    /// Whether a recorder takes query records now.
    fn records_queries(&self) -> bool {
        self.inbox.as_deref().is_some_and(CaptureInbox::queries_armed)
    }

    /// The closest point on any collider within `max_distance` of `point`.
    pub fn closest_point(
        &self,
        point: Vec3,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Option<ClosestPointResult> {
        let mask = filter.recorded_mask();
        let hit = self.queries().closest_point(point, max_distance, filter);
        self.note_query(
            RecordedQueryKind::Point,
            point,
            Vec3::ZERO,
            max_distance,
            mask,
            || match hit {
                Some(hit) => vec![hit_of(hit.entity, hit.point, hit.normal, hit.distance)],
                None => Vec::new(),
            },
        );
        hit
    }

    /// Records the query when the inbox is armed. `hits` runs only then, so a miss still records
    /// and an idle recorder builds no hit list.
    fn note_query(
        &self,
        kind: RecordedQueryKind,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter_mask: u32,
        hits: impl FnOnce() -> Vec<QueryHit>,
    ) {
        let Some(inbox) = self.inbox.as_deref() else {
            return;
        };
        if !inbox.queries_armed() {
            return;
        }
        inbox.push_query(QueryRecord {
            kind,
            tag: "scene_query".to_owned(),
            origin,
            direction,
            max_distance,
            filter_mask,
            hits: hits(),
        });
    }

    /// The same queries over borrowed resources.
    fn queries(&self) -> WorldQueries<'_> {
        WorldQueries {
            world: &self.world,
            layers: self.layers.as_deref(),
        }
    }
}

fn hit_of(entity: Entity, point: Vec3, normal: Vec3, distance: f32) -> QueryHit {
    QueryHit {
        entity: Some(entity),
        point,
        normal,
        distance,
    }
}

/// The query entry points over borrowed resources (specs/15 § 3): the system parameter
/// delegates here, and tooling that holds a `&World` (the agent protocol) builds this
/// directly.
///
/// # Example
///
/// ```
/// use std::time::Duration;
/// use regia_app::prelude::*;
/// use regia_core::math::Vec3;
/// use regia_physics::{Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, QueryFilter, RigidBody, WorldQueries};
///
/// let mut app = App::new();
/// app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(1.0 / 60.0)));
/// let mut fixed = FixedTime::default();
/// fixed.hz = 60.0;
/// app.insert_resource(fixed);
/// app.add_plugins(PhysicsPlugin);
/// app.world_mut().spawn((
///     regia_scene::Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
///     RigidBody::static_body(),
///     Collider {
///         shape: ColliderShape::Box {
///             half_extents: Vec3::new(5.0, 0.5, 5.0),
///         },
///         ..Collider::default()
///     },
/// ));
/// for _ in 0..6 {
///     app.update(); // sync the collider into the rapier world
/// }
///
/// let world = app.world().resource::<PhysicsWorld>();
/// let queries = WorldQueries { world, layers: None };
/// let hit = queries
///     .raycast(Vec3::new(0.0, 10.0, 0.0), Vec3::NEG_Y, 20.0, QueryFilter::new())
///     .expect("the ray hits the ground plate");
/// assert!((hit.distance - 10.0).abs() < 1e-3, "top face is 10 m below: {}", hit.distance);
/// ```
pub struct WorldQueries<'a> {
    /// The rapier world.
    pub world: &'a PhysicsWorld,
    /// The layer table (absent → every layer interacts).
    pub layers: Option<&'a PhysicsLayers>,
}

/// [`WorldQueries::raycast`] over any backend view; single calls and batches both run it.
pub(crate) fn raycast_in(
    ops: &dyn QueryOps,
    scope: &QueryScope<'_>,
    origin: Vec3,
    direction: Vec3,
    max_distance: f32,
) -> Option<RayHit> {
    let dir = direction.normalize_or_zero();
    if !valid_ray(origin, dir, max_distance) {
        return None;
    }
    let hit = ops.ray_closest(scope, origin, dir, max_distance)?;
    Some(RayHit {
        entity: hit.entity,
        point: origin + dir * hit.toi,
        normal: hit.normal,
        distance: hit.toi,
    })
}

/// Occlusion-only ray cast over any backend view, matching [`raycast_in`]'s `is_some()` bit for bit.
pub(crate) fn raycast_any_in(
    ops: &dyn QueryOps,
    scope: &QueryScope<'_>,
    origin: Vec3,
    direction: Vec3,
    max_distance: f32,
) -> bool {
    let dir = direction.normalize_or_zero();
    if !valid_ray(origin, dir, max_distance) {
        return false;
    }
    ops.ray_any(scope, origin, dir, max_distance)
}

/// [`WorldQueries::shapecast`] over any backend view.
pub(crate) fn shapecast_in(
    ops: &dyn QueryOps,
    scope: &QueryScope<'_>,
    shape: &ColliderShape,
    from: Transform,
    direction: Vec3,
    max_distance: f32,
) -> Option<ShapeHit> {
    if !valid_pose(&from) || !direction.is_finite() || max_distance.is_nan() || max_distance < 0.0 {
        return None;
    }
    let dir = direction.normalize_or_zero();
    let pose = (from.translation, from.rotation);
    let ShapeQuery::Done(hit) = ops.shape_cast(scope, shape, pose, dir, max_distance) else {
        tracing::warn!(target: "regia_physics", "shapecast with an invalid shape; reporting no hit");
        return None;
    };
    hit.map(|hit| ShapeHit {
        entity: hit.entity,
        point: hit.point,
        normal: hit.normal,
        time_of_impact: hit.toi,
    })
}

/// [`WorldQueries::overlap`] over any backend view.
pub(crate) fn overlap_in(
    ops: &dyn QueryOps,
    scope: &QueryScope<'_>,
    shape: &ColliderShape,
    pose: Transform,
) -> Vec<Entity> {
    if !valid_pose(&pose) {
        return Vec::new();
    }
    let pose = (pose.translation, pose.rotation);
    let ShapeQuery::Done(mut hits) = ops.overlap_shape(scope, shape, pose) else {
        tracing::warn!(target: "regia_physics", "overlap with an invalid shape; reporting no overlaps");
        return Vec::new();
    };
    hits.sort_by_key(|(collider, _)| (collider.raw, collider.generation));
    hits.into_iter().map(|(_, entity)| entity).collect()
}

impl WorldQueries<'_> {
    /// Runs `f` with the backend scope of `filter`: the layer table's query groups (query matrix
    /// row of `from` ∩ requested mask), sensor exclusion, and the entity filter.
    ///
    /// A collider with no entity (a raw collider inserted outside the ECS sync, a
    /// `destruction::add_fixed_box` wall, a destruction collider before its entity spawns) is
    /// never a candidate: every query reports entities, so such a collider closest to the query
    /// used to turn a single-hit query into a miss instead of letting the next collider answer
    /// (ADR-7417). The multi-hit queries already skipped it.
    pub(crate) fn with_scope<T>(&self, filter: &QueryFilter<'_>, f: impl FnOnce(&QueryScope<'_>) -> T) -> T {
        let allow = |entity: Entity| -> bool {
            !filter.exclude_entities.contains(&entity) && filter.predicate.map(|p| p(entity)).unwrap_or(true)
        };
        let scope = QueryScope {
            layers: self.layers,
            from_layer: filter.from_layer.as_ref(),
            layer_mask: filter.layer_mask,
            exclude_sensors: filter.exclude_sensors,
            complex: filter.is_complex(),
            allow: &allow,
        };
        let _timer = self.world.query_log.time(1, false);
        f(&scope)
    }

    /// Casts a ray; returns the closest hit (or `None`).
    ///
    /// `direction` is normalized by the call. A ray that starts on a surface reports it at
    /// distance 0. A ray that starts inside a shape (deeper than 1 mm) reports the first surface
    /// it crosses: the face where it leaves that shape, or a nearer surface of another shape. It
    /// never reports its own origin as a hit there (ADR-8721). The normal of a face the ray leaves
    /// by points out of that shape, along the ray (ADR-8801), so it never reads as a surface the
    /// ray came down onto.
    pub fn raycast(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Option<RayHit> {
        self.with_scope(&filter, |scope| {
            raycast_in(self.world, scope, origin, direction, max_distance)
        })
    }

    /// The velocity of `entity`'s collider at the world point `point`, meters per second: its
    /// body's linear velocity plus the body's spin about its center of mass (the formula the
    /// character controller uses for moving ground). `entity` is a query hit's entity. Zero for
    /// an entity without a collider, a collider without a body, or a body that does not move.
    pub fn point_velocity(&self, entity: Entity, point: Vec3) -> Vec3 {
        if !point.is_finite() {
            return Vec3::ZERO;
        }
        let Some(handle) = self.world.collider_handle_of(entity) else {
            return Vec3::ZERO;
        };
        let velocity = crate::character::ground_point_velocity(self.world, handle, point);
        if velocity.is_finite() {
            velocity
        } else {
            Vec3::ZERO
        }
    }

    /// The yaw rate of `entity`'s collider, radians per second about world up (+Y, positive
    /// turning +X towards -Z): its body's angular velocity about Y, the spin the character
    /// controller turns a character standing on it by (spec 15 § 4, ADR-10569). With
    /// [`Self::point_velocity`] this is the motion of moving ground at a point, for anything that
    /// rides it (a character's facing, feet planted on a platform). Zero for an entity without a
    /// collider, a collider without a body, a body that does not turn, or a non-finite spin.
    pub fn yaw_rate(&self, entity: Entity) -> f32 {
        let Some(handle) = self.world.collider_handle_of(entity) else {
            return 0.0;
        };
        let rate = crate::character::ground_yaw(self.world, handle);
        if rate.is_finite() { rate } else { 0.0 }
    }

    /// Casts a ray; returns every hit, sorted by distance. A shape the ray starts inside (deeper
    /// than 1 mm) is reported where the ray leaves it, with that face's outward normal, as
    /// [`Self::raycast`] does; one it does
    /// not leave within `max_distance` is not reported. A total order: distance ties
    /// (two colliders the ray meets at the same distance, e.g. coincident boxes) break by
    /// collider handle (rapier's index and generation: the index is reused as colliders are
    /// removed, so the order is deterministic for one scene history, not insertion order),
    /// and hits with a non-finite time of impact,
    /// normal or point are dropped — `partial_cmp` would compare a NaN equal to everything
    /// and the sort could return an arbitrary permutation (Rust's sort may even panic on a
    /// non-total comparator).
    pub fn raycast_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Vec<RayHit> {
        let dir = direction.normalize_or_zero();
        if !valid_ray(origin, dir, max_distance) {
            return Vec::new();
        }
        let mut hits: Vec<(RayHit, (u32, u32))> = self
            .with_scope(&filter, |scope| {
                self.world.ray_all(scope, origin, dir, max_distance)
            })
            .into_iter()
            .map(|hit| {
                (
                    RayHit {
                        entity: hit.entity,
                        point: origin + dir * hit.toi,
                        normal: hit.normal,
                        distance: hit.toi,
                    },
                    (hit.collider.raw, hit.collider.generation),
                )
            })
            .collect();
        hits.sort_by(|a, b| a.0.distance.total_cmp(&b.0.distance).then(a.1.cmp(&b.1)));
        hits.into_iter().map(|(hit, _)| hit).collect()
    }

    /// Casts `shape` from `from` along `direction` (up to `max_distance` metres).
    pub fn shapecast(
        &self,
        shape: &ColliderShape,
        from: Transform,
        direction: Vec3,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Option<ShapeHit> {
        self.with_scope(&filter, |scope| {
            shapecast_in(self.world, scope, shape, from, direction, max_distance)
        })
    }

    /// Every entity whose collider's bounding box touches the box `min..=max`, in
    /// collider-handle (rapier insertion) order — not the broad phase's, which follows
    /// rapier handle history, and not entity-id order, which parallel `Commands::spawn`
    /// reserves in thread-timing order (ADR-1347) — so effects applied in this order are
    /// the same every run. Conservative: a collider that only comes near is reported too.
    /// Unlike [`WorldQueries::overlap`] it sees heightfields, which have no exact shape test.
    pub fn overlap_aabb(&self, min: Vec3, max: Vec3, filter: QueryFilter<'_>) -> Vec<Entity> {
        if !min.is_finite() || !max.is_finite() {
            return Vec::new();
        }
        let mut hits = self.with_scope(&filter, |scope| self.world.overlap_box(scope, min, max));
        hits.sort_by_key(|(collider, _)| (collider.raw, collider.generation));
        hits.into_iter().map(|(_, entity)| entity).collect()
    }

    /// Every entity whose collider intersects `shape` at `pose`, in collider-handle (rapier
    /// insertion) order — not the broad phase's, which follows rapier handle history, and
    /// not entity-id order, which parallel `Commands::spawn` reserves in thread-timing order
    /// (ADR-1347) — so effects applied in this order are the same every run.
    pub fn overlap(&self, shape: &ColliderShape, pose: Transform, filter: QueryFilter<'_>) -> Vec<Entity> {
        self.with_scope(&filter, |scope| overlap_in(self.world, scope, shape, pose))
    }

    /// The closest point on any collider within `max_distance` of `point`, with the outward
    /// surface normal and signed distance there ([`ClosestPointResult`]).
    pub fn closest_point(
        &self,
        point: Vec3,
        max_distance: f32,
        filter: QueryFilter<'_>,
    ) -> Option<ClosestPointResult> {
        if !point.is_finite() || max_distance.is_nan() || max_distance < 0.0 {
            return None;
        }
        let hit = self.with_scope(&filter, |scope| {
            self.world.closest_point(scope, point, max_distance)
        })?;
        Some(ClosestPointResult {
            entity: hit.entity,
            point: hit.point,
            is_inside: hit.is_inside,
            normal: hit.normal,
            distance: hit.distance,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_defaults_allow_everything() {
        let f = QueryFilter::new();
        assert!(f.from_layer.is_none());
        assert!(f.layer_mask.is_none());
        assert!(!f.exclude_sensors);
        assert!(f.exclude_entities.is_empty());
        assert!(f.predicate.is_none());
        assert_eq!(f.geometry, QueryGeometry::Simple);
    }

    #[test]
    fn filter_builders_stack() {
        let excluded = [Entity::PLACEHOLDER];
        let keep = |_e: Entity| true;
        let f = QueryFilter::new()
            .layers(0b011)
            .from_layer(CollisionLayer::new(1))
            .exclude_sensors()
            .exclude_entities(&excluded)
            .predicate(&keep);
        assert_eq!(f.layer_mask, Some(0b011));
        assert!(f.exclude_sensors);
        assert_eq!(f.exclude_entities.len(), 1);
    }
}
