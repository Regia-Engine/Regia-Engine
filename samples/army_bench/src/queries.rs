// SPDX-License-Identifier: MIT-0
//! Ordered targeting batches over one tick's immutable unit snapshot (ADR-16160).

#[cfg(test)]
use std::ops::ControlFlow;

use regia_core::math::Vec3;
use regia_detsim::math;
use regia_detsim::par::{ChunkFpLog, ChunkSize, ChunkWorkers, OrderedPar};
use regia_detsim::spatial::{DetSpatial, QueryScratch};
use regia_physics::{OrderedOcclusionBatch, OrderedRayBatch, RayQuery};

use crate::sim::{LOCK_HALF_ANGLE, MUZZLE_HEIGHT, TARGET_RANGE, body, enemy_mask};

/// Queries per fixed work group, independent of the pool size.
const QUERY_CHUNK: usize = 32;

/// A unit's exact cone result, before the index-order commit.
#[derive(Debug, Default, Clone, Copy)]
struct ConeAnswer {
    locked: Option<usize>,
    seen: u64,
}

/// One group owns its spatial scratch and inline results, so workers share only the index.
#[derive(Debug)]
struct ConeChunk {
    scratch: QueryScratch,
    nearest: [Option<usize>; QUERY_CHUNK],
    answers: [ConeAnswer; QUERY_CHUNK],
}

impl Default for ConeChunk {
    fn default() -> Self {
        Self {
            scratch: QueryScratch::new(),
            nearest: [None; QUERY_CHUNK],
            answers: [ConeAnswer::default(); QUERY_CHUNK],
        }
    }
}

/// Positions and targeting filters frozen before the queries start.
#[derive(Clone, Copy)]
pub(crate) struct QuerySnapshot<'a> {
    pub positions: &'a [Vec3],
    pub pos_xz: &'a [[f32; 2]],
    pub forward: &'a [[f32; 2]],
    pub group: &'a [u8],
    pub alive: &'a [bool],
    pub all_groups: u64,
}

/// Caller-owned requests, answers and scratch, retained across ticks.
#[derive(Debug, Default)]
pub(crate) struct TargetQueryBatch {
    cones: Vec<ConeChunk>,
    fp: Vec<ChunkFpLog>,
    rays: Vec<RayQuery>,
    ray_units: Vec<usize>,
    #[cfg(test)]
    ray_output: OrderedRayBatch,
    occlusion_output: OrderedOcclusionBatch,
    flight_rays: Vec<RayQuery>,
    flight_output: OrderedRayBatch,
}

impl TargetQueryBatch {
    /// Evaluates nearest-enemy queries in fixed chunks, then commits answers and grid stats in
    /// unit order.
    #[cfg(test)]
    pub fn nearest(
        &mut self,
        spatial: &mut DetSpatial,
        snapshot: QuerySnapshot<'_>,
        nearest: &mut Vec<Option<usize>>,
        workers: ChunkWorkers<'_>,
    ) -> u64 {
        let count = snapshot.positions.len();
        let chunks = count.div_ceil(QUERY_CHUNK);
        if self.cones.len() < chunks {
            self.cones.resize_with(chunks, ConeChunk::default);
        }
        let active = &mut self.cones[..chunks];
        for chunk in active.iter_mut() {
            chunk.scratch.reserve_for(spatial);
        }
        let index: &DetSpatial = spatial;
        let executor =
            OrderedPar::new(ChunkSize::from_nonzero(std::num::NonZeroUsize::MIN)).with_workers(workers);
        executor.map_in_place(active, &mut self.fp, |ci, chunk| {
            chunk.nearest.fill(None);
            let mut reader = index.reader(&mut chunk.scratch);
            for (offset, slot) in chunk.nearest.iter_mut().enumerate() {
                let unit = ci * QUERY_CHUNK + offset;
                if unit >= count || !snapshot.alive[unit] {
                    continue;
                }
                let at = snapshot.positions[unit];
                let [ax, az] = snapshot.pos_xz[unit];
                *slot = reader.nearest(
                    body(at),
                    enemy_mask(snapshot.all_groups, snapshot.group[unit]),
                    TARGET_RANGE,
                    |other| {
                        let [ox, oz] = snapshot.pos_xz[other];
                        let (dx, dz) = (ax - ox, az - oz);
                        dx * dx + dz * dz
                    },
                );
            }
        });
        nearest.clear();
        let mut hits = 0u64;
        for chunk in active {
            spatial.absorb_stats(&chunk.scratch.take_stats());
            for &answer in chunk.nearest.iter().take(count - nearest.len()) {
                if answer.is_some() {
                    hits += 1;
                }
                nearest.push(answer);
            }
        }
        hits
    }

    /// Like [`Self::nearest`], seeding each unit with its previous tick's target so the ring
    /// early-out stops at ring 0 whenever that target (or a closer one) lies inside the unit's
    /// cell (ADR-17294). Answers are bit-identical to [`Self::nearest`].
    pub fn nearest_with_hints(
        &mut self,
        spatial: &mut DetSpatial,
        snapshot: QuerySnapshot<'_>,
        prev_nearest: &[Option<usize>],
        nearest: &mut Vec<Option<usize>>,
        workers: ChunkWorkers<'_>,
    ) -> u64 {
        let count = snapshot.positions.len();
        let chunks = count.div_ceil(QUERY_CHUNK);
        if self.cones.len() < chunks {
            self.cones.resize_with(chunks, ConeChunk::default);
        }
        let active = &mut self.cones[..chunks];
        for chunk in active.iter_mut() {
            chunk.scratch.reserve_for(spatial);
        }
        let index: &DetSpatial = spatial;
        let executor =
            OrderedPar::new(ChunkSize::from_nonzero(std::num::NonZeroUsize::MIN)).with_workers(workers);
        executor.map_in_place(active, &mut self.fp, |ci, chunk| {
            chunk.nearest.fill(None);
            let mut reader = index.reader(&mut chunk.scratch);
            for (offset, slot) in chunk.nearest.iter_mut().enumerate() {
                let unit = ci * QUERY_CHUNK + offset;
                if unit >= count || !snapshot.alive[unit] {
                    continue;
                }
                let at = snapshot.positions[unit];
                let [ax, az] = snapshot.pos_xz[unit];
                let hint = prev_nearest.get(unit).copied().flatten();
                *slot = reader.nearest_with_hint(
                    body(at),
                    enemy_mask(snapshot.all_groups, snapshot.group[unit]),
                    TARGET_RANGE,
                    hint,
                    |other| {
                        let [ox, oz] = snapshot.pos_xz[other];
                        let (dx, dz) = (ax - ox, az - oz);
                        dx * dx + dz * dz
                    },
                );
            }
        });
        nearest.clear();
        let mut hits = 0u64;
        for chunk in active {
            spatial.absorb_stats(&chunk.scratch.take_stats());
            for &answer in chunk.nearest.iter().take(count - nearest.len()) {
                if answer.is_some() {
                    hits += 1;
                }
                nearest.push(answer);
            }
        }
        hits
    }

    /// Evaluates exact cones, then applies targets, hit counts and grid counters in unit order.
    pub fn cones(
        &mut self,
        spatial: &mut DetSpatial,
        snapshot: QuerySnapshot<'_>,
        locked: &mut Vec<Option<usize>>,
        workers: ChunkWorkers<'_>,
    ) -> u64 {
        let _span = tracing::debug_span!("army_ai_cone_batch", queries = snapshot.positions.len()).entered();
        let count = snapshot.positions.len();
        let chunks = count.div_ceil(QUERY_CHUNK);
        if self.cones.len() < chunks {
            self.cones.resize_with(chunks, ConeChunk::default);
        }
        let active = &mut self.cones[..chunks];
        for chunk in active.iter_mut() {
            chunk.scratch.reserve_for(spatial);
        }
        let cos_half = math::cos(LOCK_HALF_ANGLE);
        let cos_sq = cos_half * cos_half;
        // Conservative squared-norm bounds around `math::hypot`: wide enough (0.1 % / 1 m²) that
        // every boundary ULP falls through to the exact `math::hypot` test, while skipping `hypot`
        // for definite misses and for definite hits strictly farther than the current best.
        let cos_sq_lo = cos_sq * 0.999;
        let cos_sq_hi = cos_sq * 1.001;
        let range_sq_hi = TARGET_RANGE * TARGET_RANGE + 1.0;
        let range_sq_lo = TARGET_RANGE * TARGET_RANGE - 1.0;
        let index: &DetSpatial = spatial;
        let executor =
            OrderedPar::new(ChunkSize::from_nonzero(std::num::NonZeroUsize::MIN)).with_workers(workers);
        executor.map_in_place(active, &mut self.fp, |ci, chunk| {
            chunk.answers.fill(ConeAnswer::default());
            let mut reader = index.reader(&mut chunk.scratch);
            for (offset, answer) in chunk.answers.iter_mut().enumerate() {
                let unit = ci * QUERY_CHUNK + offset;
                if unit >= count || !snapshot.alive[unit] {
                    continue;
                }
                let (at, ahead) = (snapshot.positions[unit], snapshot.forward[unit]);
                let [ax, az] = snapshot.pos_xz[unit];
                let mut best_slot: Option<usize> = None;
                let mut best_d2_lo = f32::INFINITY;
                let mut best_d2_hi = f32::INFINITY;
                let mut best_dist: Option<f32> = None;
                reader.within_sector_unordered(
                    body(at),
                    ahead,
                    cos_half,
                    TARGET_RANGE,
                    enemy_mask(snapshot.all_groups, snapshot.group[unit]),
                    |other| {
                        let [ox, oz] = snapshot.pos_xz[other];
                        let dx = ox - ax;
                        let dz = oz - az;
                        let d2 = dx * dx + dz * dz;
                        if d2 > range_sq_hi {
                            return;
                        }
                        let dot = dx * ahead[0] + dz * ahead[1];
                        if dot < 0.0 {
                            return;
                        }
                        if d2 > 1.0e-12 {
                            let dot2 = dot * dot;
                            if dot2 < cos_sq_lo * d2 {
                                return;
                            }
                            if d2 <= range_sq_lo && dot2 > cos_sq_hi * d2 {
                                if d2 > best_d2_hi {
                                    answer.seen += 1;
                                    return;
                                }
                                if d2 < best_d2_lo {
                                    answer.seen += 1;
                                    best_slot = Some(other);
                                    best_d2_lo = d2 * 0.9999 - 1.0e-4;
                                    best_d2_hi = d2 * 1.0001 + 1.0e-4;
                                    best_dist = None;
                                    return;
                                }
                            }
                        }
                        let distance = math::hypot(dx, dz);
                        if distance <= TARGET_RANGE && dot >= cos_half * distance {
                            answer.seen += 1;
                            let cur_best = best_slot.map(|b| {
                                let d = *best_dist.get_or_insert_with(|| {
                                    let [bx, bz] = snapshot.pos_xz[b];
                                    math::hypot(bx - ax, bz - az)
                                });
                                (d, b)
                            });
                            if cur_best.is_none_or(|(d, i)| (distance, other) < (d, i)) {
                                best_slot = Some(other);
                                let bd2 = distance * distance;
                                best_d2_lo = bd2 * 0.9999 - 1.0e-4;
                                best_d2_hi = bd2 * 1.0001 + 1.0e-4;
                                best_dist = Some(distance);
                            }
                        }
                    },
                );
                answer.locked = best_slot;
            }
        });
        locked.clear();
        let mut seen = 0;
        for chunk in active {
            spatial.absorb_stats(&chunk.scratch.take_stats());
            for answer in chunk.answers.iter().take(count - locked.len()) {
                locked.push(answer.locked);
                seen += answer.seen;
            }
        }
        seen
    }

    /// Queues valid rays in unit order, preserving the scalar path's target and length checks.
    /// Returns the count of chosen targets, including rays too short to cast.
    pub fn queue_lines(
        &mut self,
        positions: &[Vec3],
        locked: &[Option<usize>],
        nearest: &[Option<usize>],
    ) -> u64 {
        self.rays.clear();
        self.ray_units.clear();
        let mut selected = 0;
        for (index, (&lock, &near)) in locked.iter().zip(nearest).enumerate() {
            let Some(other) = lock.or(near) else {
                continue;
            };
            selected += 1;
            let from = positions[index] + Vec3::Y * MUZZLE_HEIGHT;
            let to = positions[other] + Vec3::Y * 0.5 - from;
            let distance = to.length();
            if distance > 0.1 {
                self.rays.push(RayQuery::new(from, to / distance, distance));
                self.ray_units.push(index);
            }
        }
        selected
    }

    /// Runs all queued rays and writes the visibility flags in original unit order.
    #[cfg(test)]
    pub fn lines(
        &mut self,
        count: usize,
        clear: &mut Vec<bool>,
        workers: ChunkWorkers<'_>,
        cast: impl FnOnce(&[RayQuery], OrderedPar<'_>, &mut OrderedRayBatch),
    ) {
        let _span = tracing::debug_span!("army_ai_line_of_fire_batch", queries = self.rays.len()).entered();
        // The chunk size is nonzero and independent of the worker count.
        let chunk =
            ChunkSize::new(QUERY_CHUNK).unwrap_or(ChunkSize::from_nonzero(std::num::NonZeroUsize::MIN));
        cast(
            &self.rays,
            OrderedPar::new(chunk).with_workers(workers),
            &mut self.ray_output,
        );
        clear.clear();
        clear.resize(count, false);
        for (&unit, hit) in self.ray_units.iter().zip(self.ray_output.hits()) {
            clear[unit] = hit.is_none();
        }
    }

    /// Runs all queued rays through an occlusion-only batch and writes visibility flags in
    /// original unit order, matching [`Self::lines`] bit for bit (ADR-17294).
    pub fn lines_occluded(
        &mut self,
        count: usize,
        clear: &mut Vec<bool>,
        workers: ChunkWorkers<'_>,
        cast: impl FnOnce(&[RayQuery], OrderedPar<'_>, &mut OrderedOcclusionBatch),
    ) {
        let _span = tracing::debug_span!("army_ai_line_of_fire_batch", queries = self.rays.len()).entered();
        let chunk =
            ChunkSize::new(QUERY_CHUNK).unwrap_or(ChunkSize::from_nonzero(std::num::NonZeroUsize::MIN));
        cast(
            &self.rays,
            OrderedPar::new(chunk).with_workers(workers),
            &mut self.occlusion_output,
        );
        clear.clear();
        clear.resize(count, false);
        for (&unit, &blocked) in self.ray_units.iter().zip(self.occlusion_output.blocked()) {
            clear[unit] = !blocked;
        }
    }

    /// Casts a batch of in-flight shot wall rays in parallel and returns hits in input order.
    pub fn flight_lines(
        &mut self,
        segments: impl ExactSizeIterator<Item = (Vec3, Vec3)>,
        workers: ChunkWorkers<'_>,
        cast: impl FnOnce(&[RayQuery], OrderedPar<'_>, &mut OrderedRayBatch),
    ) -> &[Option<regia_physics::RayHit>] {
        self.flight_rays.clear();
        self.flight_rays.reserve(segments.len());
        for (origin, travel) in segments {
            let length = travel.length();
            self.flight_rays
                .push(RayQuery::new(origin, travel / length.max(1e-6), length));
        }
        let chunk =
            ChunkSize::new(QUERY_CHUNK).unwrap_or(ChunkSize::from_nonzero(std::num::NonZeroUsize::MIN));
        cast(
            &self.flight_rays,
            OrderedPar::new(chunk).with_workers(workers),
            &mut self.flight_output,
        );
        self.flight_output.hits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{UNIT_LAYER, WORLD_LAYER, mix};
    use regia_app::{App, FixedTime, TimeUpdateStrategy};
    use regia_core::math::Vec3;
    use regia_detsim::broadphase::{BroadphaseConfig, FloorRule};
    use regia_detsim::spatial::SpatialRow;
    use regia_physics::{
        BatchOptions, Collider, ColliderShape, CollisionLayer, PhysicsLayers, PhysicsPlugin, PhysicsWorld,
        QueryFilter, RigidBody, WorldQueries,
    };
    use regia_scene::Transform;
    use std::time::Duration;

    #[test]
    fn seeded_cones_and_lines_match_one_by_one_at_every_worker_count() {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed);
        app.add_plugins(PhysicsPlugin);
        app.insert_resource(crate::scene::layers().expect("valid targeting layers"));
        for i in 0..65 {
            let at = if i == 0 {
                Vec3::new(0.0, -4.0, 0.0)
            } else {
                Vec3::new((i % 8) as f32 * 35.0 - 130.0, 2.0, (i / 8) as f32 * 35.0 - 130.0)
            };
            app.world_mut().spawn((
                RigidBody::static_body(),
                Transform::from_translation(at),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: if i == 0 {
                            Vec3::new(500.0, 2.0, 500.0)
                        } else {
                            Vec3::splat(4.0)
                        },
                    },
                    layer: CollisionLayer::new(WORLD_LAYER),
                    ..Collider::default()
                },
            ));
        }
        app.finish_plugins();
        app.update();
        app.update();
        let physics = WorldQueries {
            world: app.world().resource::<PhysicsWorld>(),
            layers: Some(app.world().resource::<PhysicsLayers>()),
        };
        let mut batch = TargetQueryBatch::default();
        let mut output = Vec::new();
        let mut clear = Vec::new();
        for count in [0usize, 1, 7, 8, 9, 63, 64, 65, 203, 432, 9, 432] {
            let positions: Vec<_> = (0..count)
                .map(|i| {
                    let seed = mix(77, i as u64, 0);
                    Vec3::new(
                        (seed as u16) as f32 / 128.0 - 256.0,
                        1.0,
                        ((seed >> 16) as u16) as f32 / 128.0 - 256.0,
                    )
                })
                .collect();
            let forward: Vec<_> = (0..count)
                .map(|i| {
                    let angle = (mix(77, i as u64, 1) as u16) as f32 * (std::f32::consts::TAU / 65536.0);
                    [math::sin(angle), math::cos(angle)]
                })
                .collect();
            let group: Vec<_> = (0..count).map(|i| (i % 8) as u8).collect();
            let alive: Vec<_> = (0..count).map(|i| !i.is_multiple_of(13)).collect();
            let pos_xz: Vec<_> = positions.iter().map(|p| [p.x, p.z]).collect();
            let snapshot = QuerySnapshot {
                positions: &positions,
                pos_xz: &pos_xz,
                forward: &forward,
                group: &group,
                alive: &alive,
                all_groups: 255,
            };
            let mut spatial = DetSpatial::new(BroadphaseConfig {
                cell_size: 40.0,
                max_cells: 1024,
                floor_rule: FloorRule::Never,
                ..BroadphaseConfig::default()
            });
            spatial
                .build_from(&positions, |i, &at| SpatialRow {
                    slot: i,
                    body: body(at),
                    group_mask: if alive[i] { 1 << group[i] } else { 0 },
                    flags: 0,
                })
                .expect("valid slots");
            spatial.reset_stats();
            let nearest: Vec<_> = positions
                .iter()
                .enumerate()
                .map(|(i, &at)| {
                    if alive[i] {
                        spatial.nearest(body(at), enemy_mask(255, group[i]), TARGET_RANGE, |other| {
                            let to = positions[other] - at;
                            to.x * to.x + to.z * to.z
                        })
                    } else {
                        None
                    }
                })
                .collect();
            let expected_nearest_stats = spatial.stats();
            let expected_nearest_hits = nearest.iter().flatten().count() as u64;
            spatial.reset_stats();
            let mut locks = Vec::new();
            let mut seen = 0;
            let cos_half = math::cos(LOCK_HALF_ANGLE);
            for i in 0..count {
                let (at, ahead) = (positions[i], forward[i]);
                let mut best: Option<(f32, usize)> = None;
                if alive[i] {
                    let _ = spatial.within_sector(
                        body(at),
                        ahead,
                        cos_half,
                        TARGET_RANGE,
                        enemy_mask(255, group[i]),
                        |other| {
                            let to = positions[other] - at;
                            let distance = math::hypot(to.x, to.z);
                            if distance <= TARGET_RANGE
                                && to.x * ahead[0] + to.z * ahead[1] >= cos_half * distance
                            {
                                seen += 1;
                                if best.is_none_or(|(d, j)| (distance, other) < (d, j)) {
                                    best = Some((distance, other));
                                }
                            }
                            ControlFlow::Continue(())
                        },
                    );
                }
                locks.push(best.map(|(_, i)| i));
            }
            let expected_stats = spatial.stats();
            let expected_clear: Vec<_> = (0..count)
                .map(|i| {
                    let Some(other) = locks[i].or(nearest[i]) else {
                        return false;
                    };
                    let from = positions[i] + Vec3::Y * MUZZLE_HEIGHT;
                    let to = positions[other] + Vec3::Y * 0.5 - from;
                    let distance = to.length();
                    distance > 0.1
                        && physics
                            .raycast(
                                from,
                                to / distance,
                                distance,
                                QueryFilter::new()
                                    .from_layer(CollisionLayer::new(UNIT_LAYER))
                                    .layers(1 << WORLD_LAYER),
                            )
                            .is_none()
                })
                .collect();
            if count == 432 {
                assert!(expected_clear.iter().any(|&clear| clear));
                assert!(
                    expected_clear
                        .iter()
                        .enumerate()
                        .any(|(i, &clear)| { locks[i].or(nearest[i]).is_some() && !clear })
                );
            }
            let mut nearest_out = Vec::new();
            for workers in [1, 2, 4, 8] {
                let pool = regia_core::tasks::dedicated_pool(workers, "army-query-test");
                let workers = ChunkWorkers::Pool(&pool);
                for _ in 0..2 {
                    spatial.reset_stats();
                    assert_eq!(
                        batch.nearest(&mut spatial, snapshot, &mut nearest_out, workers),
                        expected_nearest_hits
                    );
                    assert_eq!(nearest_out, nearest);
                    assert_eq!(spatial.stats(), expected_nearest_stats);
                    let mut hinted_out = Vec::new();
                    assert_eq!(
                        batch.nearest_with_hints(&mut spatial, snapshot, &nearest, &mut hinted_out, workers),
                        expected_nearest_hits
                    );
                    assert_eq!(hinted_out, nearest);
                    spatial.reset_stats();
                    assert_eq!(batch.cones(&mut spatial, snapshot, &mut output, workers), seen);
                    assert_eq!(output, locks);
                    assert_eq!(spatial.stats(), expected_stats);
                    let selected = batch.queue_lines(&positions, &output, &nearest);
                    assert_eq!(
                        selected,
                        locks
                            .iter()
                            .zip(&nearest)
                            .filter(|(lock, near)| lock.or(**near).is_some())
                            .count() as u64
                    );
                    batch.lines(count, &mut clear, workers, |rays, executor, result| {
                        physics.raycast_batch_ordered(
                            rays,
                            &BatchOptions::new()
                                .from_layer(CollisionLayer::new(UNIT_LAYER))
                                .layers(1 << WORLD_LAYER),
                            executor,
                            result,
                        );
                    });
                    assert_eq!(clear, expected_clear);
                    let mut clear_occ = Vec::new();
                    batch.lines_occluded(count, &mut clear_occ, workers, |rays, executor, result| {
                        physics.raycast_any_batch_ordered(
                            rays,
                            &BatchOptions::new()
                                .from_layer(CollisionLayer::new(UNIT_LAYER))
                                .layers(1 << WORLD_LAYER),
                            executor,
                            result,
                        );
                    });
                    assert_eq!(clear_occ, expected_clear);
                }
            }
        }
    }
}

#[cfg(test)]
mod edge_tests {
    use super::*;
    use regia_detsim::broadphase::{BroadphaseConfig, FloorRule};
    use regia_detsim::spatial::SpatialRow;

    #[test]
    fn cones_keep_ties_range_edges_coincident_targets_and_dead_rows() {
        let positions = [
            Vec3::ZERO,
            Vec3::new(0.0, 0.0, 100.0),
            Vec3::new(0.0, 0.0, 100.0),
            Vec3::new(0.0, 0.0, TARGET_RANGE),
            Vec3::new(0.0, 0.0, TARGET_RANGE.next_up()),
            Vec3::new(0.0, 0.0, -10.0),
            Vec3::ZERO,
        ];
        let forward = [[0.0, 1.0]; 7];
        let group = [0, 1, 1, 1, 1, 1, 1];
        let mut alive = [true; 7];
        let mut spatial = DetSpatial::new(BroadphaseConfig {
            floor_rule: FloorRule::Never,
            max_cells: 128,
            ..BroadphaseConfig::default()
        });
        let mut batch = TargetQueryBatch::default();
        let mut locks = Vec::new();
        for coincident in [false, true] {
            alive[6] = coincident;
            spatial
                .build_from(&positions, |i, &at| SpatialRow {
                    slot: i,
                    body: body(at),
                    group_mask: if alive[i] { 1 << group[i] } else { 0 },
                    flags: 0,
                })
                .expect("valid slots");
            let pos_xz: Vec<_> = positions.iter().map(|p| [p.x, p.z]).collect();
            let snapshot = QuerySnapshot {
                positions: &positions,
                pos_xz: &pos_xz,
                forward: &forward,
                group: &group,
                alive: &alive,
                all_groups: 3,
            };
            let seen = batch.cones(&mut spatial, snapshot, &mut locks, ChunkWorkers::Serial);
            assert_eq!(seen, if coincident { 6 } else { 4 });
            assert_eq!(locks[0], Some(if coincident { 6 } else { 1 }));
            if !coincident {
                assert_eq!(locks[6], None);
            }
        }
    }

    #[test]
    fn short_and_missing_lines_keep_their_scalar_blocked_flags() {
        let positions = [
            Vec3::ZERO,
            Vec3::new(0.0, MUZZLE_HEIGHT - 0.5, 0.0),
            Vec3::new(f32::NAN, 0.0, 0.0),
        ];
        let mut batch = TargetQueryBatch::default();
        let selected = batch.queue_lines(&positions, &[Some(1), None, Some(0)], &[None; 3]);
        assert_eq!(selected, 2);
        assert!(batch.rays.is_empty());
        let mut clear = vec![true; 3];
        batch.lines(3, &mut clear, ChunkWorkers::Serial, |rays, _, _| {
            assert!(rays.is_empty())
        });
        assert_eq!(clear, [false; 3]);
    }
}
