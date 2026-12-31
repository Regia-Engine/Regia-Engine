// SPDX-License-Identifier: MPL-2.0
//! Many scene queries in one call: [`WorldQueries::raycast_batch`], [`WorldQueries::shapecast_batch`]
//! and [`WorldQueries::overlap_batch`] answer a slice of queries on several threads and return the
//! answers in input order.
//!
//! The index the queries read is synchronized once, before the first worker starts, and only read
//! after that. Each answer comes from the same function the single call runs, over the same state, so
//! a batch returns what a loop of single calls returns, on any number of threads.
//!
//! Batches split into chunks of [`QUERY_BATCH_CHUNK`] queries. The size is fixed, so the split never
//! depends on the machine.
//!
//! Provenance: the split-claim-concatenate scheme is the engine's own (ADR-16072), over the
//! [`TaskExecutor`] contract of `regia_phys_core`.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use regia_core::clock::Instant;
use regia_core::math::Vec3;
use regia_core::tasks::ComputePool;
use regia_detsim::par::{ChunkFpLog, OrderedPar};
use regia_ecs::prelude::Entity;
use regia_phys_core::solver::tasks::MAX_WORKERS;
use regia_phys_core::{SerialExecutor, TaskExecutor};
use regia_scene::Transform;

use crate::backend::{QueryOps, QueryScope, with_shared_queries_masked};
use crate::components::{ColliderShape, CollisionLayer};
use crate::queries::{
    QueryGeometry, RayHit, ShapeHit, WorldQueries, overlap_in, raycast_any_in, raycast_in, shapecast_in,
};

/// Queries one worker takes at a time. Large enough that claiming a chunk costs nothing next to its
/// queries, small enough that a few expensive queries do not leave the other workers idle.
pub const QUERY_BATCH_CHUNK: usize = 8;

/// One ray of a batch ([`WorldQueries::raycast_batch`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RayQuery {
    /// Where the ray starts.
    pub origin: Vec3,
    /// Its direction; the call normalizes it.
    pub direction: Vec3,
    /// How far it reaches, meters.
    pub max_distance: f32,
    /// An entity this ray never hits, usually the one it starts from.
    pub exclude: Option<Entity>,
}

impl RayQuery {
    /// A ray from `origin` along `direction`.
    pub const fn new(origin: Vec3, direction: Vec3, max_distance: f32) -> Self {
        Self {
            origin,
            direction,
            max_distance,
            exclude: None,
        }
    }

    /// The ray that ends at `target`: a hit nearer than the target blocks the line of fire. Equal
    /// points give a ray without a direction, which hits nothing.
    pub fn between(origin: Vec3, target: Vec3) -> Self {
        let path = target - origin;
        Self::new(origin, path, path.length())
    }

    /// Never hit `entity`.
    #[must_use]
    pub const fn excluding(mut self, entity: Entity) -> Self {
        self.exclude = Some(entity);
        self
    }
}

/// Reusable result and floating-point-log buffers for ordered ray batches (ADR-16160).
///
/// Keep this beside the caller's ray vector between ticks. Buffers grow only when a larger
/// batch arrives. The task pool can still allocate its scoped task bookkeeping.
#[derive(Debug, Default)]
pub struct OrderedRayBatch {
    hits: Vec<Option<RayHit>>,
    scratch: Vec<ChunkFpLog>,
    fp: ChunkFpLog,
}

impl OrderedRayBatch {
    /// Empty buffers, grown by the first batch.
    pub fn new() -> Self {
        Self::default()
    }

    /// The last batch's closest hits, in input order.
    pub fn hits(&self) -> &[Option<RayHit>] {
        &self.hits
    }

    /// Guard findings from the last batch, merged in fixed chunk order.
    pub fn fp_log(&self) -> ChunkFpLog {
        self.fp
    }
}

/// Reusable boolean-hit and floating-point-log buffers for ordered occlusion ray batches
/// (ADR-17294).
///
/// Keep this beside the caller's ray vector between ticks. Buffers grow only when a larger batch
/// arrives, and the serial executor allocates nothing when warm.
#[derive(Debug, Default)]
pub struct OrderedOcclusionBatch {
    blocked: Vec<bool>,
    scratch: Vec<ChunkFpLog>,
    fp: ChunkFpLog,
}

impl OrderedOcclusionBatch {
    /// Empty buffers, grown by the first batch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether each ray in the last batch hit any allowed collider, in input order.
    pub fn blocked(&self) -> &[bool] {
        &self.blocked
    }

    /// Guard findings from the last batch, merged in fixed chunk order.
    pub fn fp_log(&self) -> ChunkFpLog {
        self.fp
    }

    /// Populates the occlusion buffer from full raycast hits (used when query capture is armed).
    pub(crate) fn set_from_hits(&mut self, hits: &[Option<RayHit>], fp: ChunkFpLog) {
        self.blocked.clear();
        self.blocked.extend(hits.iter().map(Option::is_some));
        self.fp = fp;
    }
}

/// One shape cast of a batch ([`WorldQueries::shapecast_batch`]).
#[derive(Debug, Clone, Copy)]
pub struct ShapeCastQuery<'a> {
    /// The shape to sweep.
    pub shape: &'a ColliderShape,
    /// Its pose at the start of the sweep.
    pub from: Transform,
    /// The sweep direction; the call normalizes it.
    pub direction: Vec3,
    /// How far it sweeps, meters.
    pub max_distance: f32,
    /// An entity this cast never hits.
    pub exclude: Option<Entity>,
}

impl<'a> ShapeCastQuery<'a> {
    /// Sweeps `shape` from `from` along `direction`.
    pub const fn new(shape: &'a ColliderShape, from: Transform, direction: Vec3, max_distance: f32) -> Self {
        Self {
            shape,
            from,
            direction,
            max_distance,
            exclude: None,
        }
    }

    /// Never hit `entity`.
    #[must_use]
    pub const fn excluding(mut self, entity: Entity) -> Self {
        self.exclude = Some(entity);
        self
    }
}

/// One overlap test of a batch ([`WorldQueries::overlap_batch`]).
#[derive(Debug, Clone, Copy)]
pub struct OverlapQuery<'a> {
    /// The shape to test.
    pub shape: &'a ColliderShape,
    /// Its pose.
    pub pose: Transform,
    /// An entity this test never reports.
    pub exclude: Option<Entity>,
}

impl<'a> OverlapQuery<'a> {
    /// Tests `shape` at `pose`.
    pub const fn new(shape: &'a ColliderShape, pose: Transform) -> Self {
        Self {
            shape,
            pose,
            exclude: None,
        }
    }

    /// Never report `entity`.
    #[must_use]
    pub const fn excluding(mut self, entity: Entity) -> Self {
        self.exclude = Some(entity);
        self
    }
}

/// A batch predicate: the query's position in the batch, and the entity it would hit.
pub type BatchPredicate<'a> = &'a (dyn Fn(usize, Entity) -> bool + Sync);

/// What every query of a batch may hit, and the threads the batch runs on.
///
/// The filter fields mean what they mean in [`QueryFilter`](crate::QueryFilter). The default hits
/// everything and runs on the compute pool.
#[derive(Clone, Copy, Default)]
pub struct BatchOptions<'a> {
    from_layer: Option<CollisionLayer>,
    layer_mask: Option<u32>,
    exclude_sensors: bool,
    exclude_entities: &'a [Entity],
    predicate: Option<BatchPredicate<'a>>,
    geometry: QueryGeometry,
    executor: Option<&'a dyn TaskExecutor>,
}

impl<'a> BatchOptions<'a> {
    /// Everything is hittable; the batch runs on the compute pool.
    pub fn new() -> Self {
        Self::default()
    }

    /// Which shape of each collider to test (default `Simple`).
    #[must_use]
    pub const fn geometry(mut self, geometry: QueryGeometry) -> Self {
        self.geometry = geometry;
        self
    }

    /// The queries belong to this layer (selects a query-matrix row).
    #[must_use]
    pub const fn from_layer(mut self, layer: CollisionLayer) -> Self {
        self.from_layer = Some(layer);
        self
    }

    /// Only hit colliders on these layers (bitmask `1 << layer_index`).
    #[must_use]
    pub const fn layers(mut self, mask: u32) -> Self {
        self.layer_mask = Some(mask);
        self
    }

    /// Skip sensor colliders.
    #[must_use]
    pub const fn exclude_sensors(mut self) -> Self {
        self.exclude_sensors = true;
        self
    }

    /// No query hits colliders owned by these entities. Each query can also exclude one entity of
    /// its own.
    #[must_use]
    pub const fn exclude_entities(mut self, entities: &'a [Entity]) -> Self {
        self.exclude_entities = entities;
        self
    }

    /// Only hit entities for which `predicate(query, entity)` returns `true`.
    ///
    /// Worker threads call it at the same time and in no fixed order. It must depend on nothing but
    /// its arguments and data that does not change during the batch.
    #[must_use]
    pub const fn predicate(mut self, predicate: BatchPredicate<'a>) -> Self {
        self.predicate = Some(predicate);
        self
    }

    /// Runs the batch on `executor` instead of the compute pool. [`SerialExecutor`] keeps it on the
    /// calling thread. The answers are the same on every executor.
    #[must_use]
    pub const fn executor(mut self, executor: &'a dyn TaskExecutor) -> Self {
        self.executor = Some(executor);
        self
    }

    /// The layer mask these options record. An unset mask records as every layer.
    pub(crate) fn recorded_mask(&self) -> u32 {
        self.layer_mask.unwrap_or(u32::MAX)
    }
}

/// Runs batches on the engine's [`ComputePool`]: the calling thread takes worker 0 and the pool's
/// threads take the others.
///
/// For [`BatchOptions::executor`] (where it is the default) and for
/// [`SpatialBatch::run`](regia_phys_core::spatial_batch::SpatialBatch::run). Never hold a lock that
/// a pool task may want while a batch runs on it.
#[derive(Debug, Clone, Copy, Default)]
pub struct ComputeExecutor;

impl TaskExecutor for ComputeExecutor {
    fn max_concurrency(&self) -> usize {
        if cfg!(target_arch = "wasm32") {
            return 1;
        }
        (ComputePool::get().thread_num() + 1).min(MAX_WORKERS)
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        let workers = worker_count.min(self.max_concurrency());
        if workers <= 1 {
            f(0);
            return;
        }
        regia_core::tasks::scope(|scope| {
            for worker in 1..workers {
                scope.spawn(async move { f(worker) });
            }
            f(0);
        });
    }
}

/// Answers `queries` with `one(query index, query)` in chunks of [`QUERY_BATCH_CHUNK`], on up to as
/// many workers as `executor` has, and returns the answers in input order.
fn run_chunks<Q: Sync, R: Send>(
    queries: &[Q],
    executor: &dyn TaskExecutor,
    one: impl Fn(usize, &Q) -> R + Sync,
) -> Vec<R> {
    let chunks = queries.len().div_ceil(QUERY_BATCH_CHUNK);
    let workers = executor.max_concurrency().min(chunks);
    if workers <= 1 {
        return queries.iter().enumerate().map(|(i, q)| one(i, q)).collect();
    }
    let slots: Vec<Mutex<Vec<R>>> = (0..chunks).map(|_| Mutex::new(Vec::new())).collect();
    let next = AtomicUsize::new(0);
    executor.run_workers(workers, &|_worker| {
        loop {
            let chunk = next.fetch_add(1, Ordering::Relaxed);
            let Some(slot) = slots.get(chunk) else {
                return;
            };
            let start = chunk * QUERY_BATCH_CHUNK;
            let end = (start + QUERY_BATCH_CHUNK).min(queries.len());
            let answers: Vec<R> = queries[start..end]
                .iter()
                .enumerate()
                .map(|(i, q)| one(start + i, q))
                .collect();
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = answers;
        }
    });
    let mut out = Vec::with_capacity(queries.len());
    for slot in slots {
        out.extend(slot.into_inner().unwrap_or_else(PoisonError::into_inner));
    }
    out
}

impl WorldQueries<'_> {
    /// Casts every ray and returns the closest hit of each, in the order of `rays`.
    ///
    /// Answer `i` is what [`WorldQueries::raycast`] returns for ray `i` with the same filter. One
    /// call for all units is the fast way to test many lines of fire against terrain and props.
    ///
    /// # Example
    ///
    /// ```
    /// use regia_core::math::Vec3;
    /// use regia_physics::{BatchOptions, PhysicsWorld, RayQuery, WorldQueries};
    ///
    /// let world = PhysicsWorld::default();
    /// let queries = WorldQueries { world: &world, layers: None };
    /// let muzzle = Vec3::new(0.0, 2.0, 0.0);
    /// let lines = [
    ///     RayQuery::between(muzzle, Vec3::new(40.0, 1.0, 0.0)),
    ///     RayQuery::between(muzzle, Vec3::new(0.0, 1.0, 60.0)),
    /// ];
    /// let blocked = queries.raycast_batch(&lines, &BatchOptions::new());
    /// assert_eq!(blocked, [None, None], "an empty world blocks nothing");
    /// ```
    pub fn raycast_batch(&self, rays: &[RayQuery], options: &BatchOptions<'_>) -> Vec<Option<RayHit>> {
        self.run_batch(
            rays,
            options,
            |ray| ray.exclude,
            |ops, scope, ray| raycast_in(ops, scope, ray.origin, ray.direction, ray.max_distance),
        )
    }

    /// Casts `rays` through one shared query index using the ordered parallel map, writing the
    /// closest hits into caller-owned `output`. Answers match [`Self::raycast`] bit for bit.
    ///
    /// `executor` fixes the chunk size and workers; `options.executor` is unused by this method.
    /// Filters retain their usual meaning. Buffers retain their high-water capacity, and no
    /// per-query result vector is constructed. See [`OrderedRayBatch`] for allocation limits.
    pub fn raycast_batch_ordered(
        &self,
        rays: &[RayQuery],
        options: &BatchOptions<'_>,
        executor: OrderedPar<'_>,
        output: &mut OrderedRayBatch,
    ) {
        let _span = tracing::debug_span!("physics_query_batch_ordered", queries = rays.len()).entered();
        output.hits.resize(rays.len(), None);
        if rays.is_empty() {
            output.scratch.clear();
            output.fp = ChunkFpLog::default();
            return;
        }
        let _timer = self.world.query_log.time(rays.len(), true);
        let groups = match self.layers {
            Some(layers) => layers.rapier_query_groups(options.from_layer.as_ref(), options.layer_mask),
            None => rapier3d::geometry::InteractionGroups::all(),
        };
        with_shared_queries_masked(self.world, groups, |ops| {
            output.fp = executor.map_in_place(&mut output.hits, &mut output.scratch, |index, hit| {
                let ray = &rays[index];
                let allow = |entity: Entity| {
                    ray.exclude != Some(entity)
                        && !options.exclude_entities.contains(&entity)
                        && options.predicate.is_none_or(|allowed| allowed(index, entity))
                };
                let scope = QueryScope {
                    layers: self.layers,
                    from_layer: options.from_layer.as_ref(),
                    layer_mask: options.layer_mask,
                    exclude_sensors: options.exclude_sensors,
                    complex: options.geometry == QueryGeometry::Complex,
                    allow: &allow,
                };
                *hit = raycast_in(ops, &scope, ray.origin, ray.direction, ray.max_distance);
            });
        });
    }

    /// Casts `rays` for boolean occlusion through one shared query index using the ordered
    /// parallel map, writing `true` for blocked rays into caller-owned `output` (ADR-17294).
    ///
    /// Each entry matches [`Self::raycast`]'s `is_some()` bit for bit while allowing backends to
    /// stop on the first hit past `INSIDE_START` and skip hit-normal transforms.
    pub fn raycast_any_batch_ordered(
        &self,
        rays: &[RayQuery],
        options: &BatchOptions<'_>,
        executor: OrderedPar<'_>,
        output: &mut OrderedOcclusionBatch,
    ) {
        let _span = tracing::debug_span!("physics_query_batch_ordered", queries = rays.len()).entered();
        output.blocked.resize(rays.len(), false);
        if rays.is_empty() {
            output.scratch.clear();
            output.fp = ChunkFpLog::default();
            return;
        }
        let _timer = self.world.query_log.time(rays.len(), true);
        let groups = match self.layers {
            Some(layers) => layers.rapier_query_groups(options.from_layer.as_ref(), options.layer_mask),
            None => rapier3d::geometry::InteractionGroups::all(),
        };
        with_shared_queries_masked(self.world, groups, |ops| {
            output.fp = executor.map_in_place(&mut output.blocked, &mut output.scratch, |index, hit| {
                let ray = &rays[index];
                let allow = |entity: Entity| {
                    ray.exclude != Some(entity)
                        && !options.exclude_entities.contains(&entity)
                        && options.predicate.is_none_or(|allowed| allowed(index, entity))
                };
                let scope = QueryScope {
                    layers: self.layers,
                    from_layer: options.from_layer.as_ref(),
                    layer_mask: options.layer_mask,
                    exclude_sensors: options.exclude_sensors,
                    complex: options.geometry == QueryGeometry::Complex,
                    allow: &allow,
                };
                *hit = raycast_any_in(ops, &scope, ray.origin, ray.direction, ray.max_distance);
            });
        });
    }

    /// Sweeps every shape and returns the first hit of each, in the order of `casts`. Answer `i` is
    /// what [`WorldQueries::shapecast`] returns for cast `i` with the same filter.
    pub fn shapecast_batch(
        &self,
        casts: &[ShapeCastQuery<'_>],
        options: &BatchOptions<'_>,
    ) -> Vec<Option<ShapeHit>> {
        self.run_batch(
            casts,
            options,
            |cast| cast.exclude,
            |ops, scope, cast| {
                shapecast_in(
                    ops,
                    scope,
                    cast.shape,
                    cast.from,
                    cast.direction,
                    cast.max_distance,
                )
            },
        )
    }

    /// Tests every shape and returns the entities each one intersects, in the order of `tests`.
    /// Answer `i` is what [`WorldQueries::overlap`] returns for test `i` with the same filter,
    /// entities in collider-handle order.
    pub fn overlap_batch(&self, tests: &[OverlapQuery<'_>], options: &BatchOptions<'_>) -> Vec<Vec<Entity>> {
        self.run_batch(
            tests,
            options,
            |test| test.exclude,
            |ops, scope, test| overlap_in(ops, scope, test.shape, test.pose),
        )
    }

    /// Runs `one` for every query over one shared index, with the scope `options` and the query's own
    /// excluded entity give it.
    fn run_batch<Q: Sync, R: Send>(
        &self,
        queries: &[Q],
        options: &BatchOptions<'_>,
        excluded: impl Fn(&Q) -> Option<Entity> + Sync,
        one: impl Fn(&dyn QueryOps, &QueryScope<'_>, &Q) -> R + Sync,
    ) -> Vec<R> {
        if queries.is_empty() {
            return Vec::new();
        }
        let _span = tracing::debug_span!("physics_query_batch", queries = queries.len()).entered();
        let _timer = self.world.query_log.time(queries.len(), true);
        // One chunk never leaves the calling thread, so it must not start the pool either.
        let executor: &dyn TaskExecutor = match options.executor {
            _ if queries.len() <= QUERY_BATCH_CHUNK => &SerialExecutor,
            Some(executor) => executor,
            None => &ComputeExecutor,
        };
        let groups = match self.layers {
            Some(layers) => layers.rapier_query_groups(options.from_layer.as_ref(), options.layer_mask),
            None => rapier3d::geometry::InteractionGroups::all(),
        };
        with_shared_queries_masked(self.world, groups, |ops| {
            run_chunks(queries, executor, |index, query| {
                let own = excluded(query);
                let allow = |entity: Entity| -> bool {
                    own != Some(entity)
                        && !options.exclude_entities.contains(&entity)
                        && options.predicate.is_none_or(|allowed| allowed(index, entity))
                };
                let scope = QueryScope {
                    layers: self.layers,
                    from_layer: options.from_layer.as_ref(),
                    layer_mask: options.layer_mask,
                    exclude_sensors: options.exclude_sensors,
                    complex: options.geometry == QueryGeometry::Complex,
                    allow: &allow,
                };
                one(ops, &scope, query)
            })
        })
    }
}

/// How many scene queries the last completed frame ran, and their cost
/// ([`PhysicsWorld::query_stats`](crate::PhysicsWorld::query_stats)).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct QueryFrameStats {
    /// Queries answered, each query of a batch counted.
    pub queries: u64,
    /// Batch calls.
    pub batches: u64,
    /// Time the calling threads spent in queries, in milliseconds. A batch counts from its call to
    /// its return, so this falls as more threads share the work.
    pub ms: f64,
}

/// Counts scene queries through a shared reference; [`QueryLog::end_frame`] closes a frame.
#[derive(Debug, Default)]
pub(crate) struct QueryLog {
    queries: AtomicU64,
    batches: AtomicU64,
    nanos: AtomicU64,
    last_frame: QueryFrameStats,
}

impl QueryLog {
    /// Counts `queries` queries now and their time when the guard drops.
    pub(crate) fn time(&self, queries: usize, batch: bool) -> QueryTimer<'_> {
        self.queries.fetch_add(queries as u64, Ordering::Relaxed);
        self.batches.fetch_add(u64::from(batch), Ordering::Relaxed);
        QueryTimer {
            log: self,
            started: Instant::now(),
        }
    }

    /// Makes the counts so far the last frame's and starts the next frame at zero.
    pub(crate) fn end_frame(&mut self) {
        self.last_frame = QueryFrameStats {
            queries: std::mem::take(self.queries.get_mut()),
            batches: std::mem::take(self.batches.get_mut()),
            ms: std::mem::take(self.nanos.get_mut()) as f64 / 1.0e6,
        };
    }

    /// The last completed frame.
    pub(crate) fn last_frame(&self) -> QueryFrameStats {
        self.last_frame
    }
}

/// Adds the time since [`QueryLog::time`] when dropped.
pub(crate) struct QueryTimer<'a> {
    log: &'a QueryLog,
    started: Instant,
}

impl Drop for QueryTimer<'_> {
    fn drop(&mut self) {
        let nanos = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.log.nanos.fetch_add(nanos, Ordering::Relaxed);
    }
}
