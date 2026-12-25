// SPDX-License-Identifier: MPL-2.0
//! The batch half of the `many_unit_queries` bench.

use std::time::Instant;

use regia_phys_core::spatial_batch::{SpatialBatch, SpatialQuery};
use regia_physics::{
    BatchOptions, ComputeExecutor, QUERY_BATCH_CHUNK, RayQuery, SerialExecutor, TaskExecutor,
};

use crate::ms;
use crate::scene::{Answers, CONE_COS, CONE_REACH, SIGHT, Scene};

/// Whether this build has the batch calls.
pub const AVAILABLE: bool = true;

#[derive(Default)]
pub struct Batches {
    nearest: SpatialBatch,
    cone: SpatialBatch,
}

impl Batches {
    /// The three questions of every unit as three batches. Times include filling the batches and
    /// reading the answers back.
    pub fn run(&mut self, scene: &Scene, parallel: bool, answers: &mut Answers) -> [f64; 3] {
        let executor: &dyn TaskExecutor = if parallel {
            &ComputeExecutor
        } else {
            &SerialExecutor
        };

        let started = Instant::now();
        self.nearest.clear();
        for unit in 0..scene.units() {
            self.nearest.push(SpatialQuery::nearest(
                scene.body(unit),
                SIGHT,
                scene.enemies(unit),
            ));
        }
        self.nearest.run(&scene.index, executor);
        answers
            .nearest
            .extend((0..scene.units()).map(|unit| self.nearest.first(unit).map(|hit| hit.slot)));
        let nearest = ms(started);

        let started = Instant::now();
        self.cone.clear();
        for unit in 0..scene.units() {
            self.cone.push(SpatialQuery::sector(
                scene.body(unit),
                scene.facing(unit),
                CONE_COS,
                CONE_REACH,
                scene.enemies(unit),
            ));
        }
        self.cone.run(&scene.index, executor);
        for unit in 0..scene.units() {
            answers
                .cone
                .extend(self.cone.hits(unit).iter().map(|hit| hit.slot));
            answers.cone_ends.push(answers.cone.len());
        }
        let cone = ms(started);

        let started = Instant::now();
        let rays: Vec<RayQuery> = (0..scene.units())
            .map(|unit| {
                let (from, to) = scene.fire_line(unit, answers.nearest[unit]);
                RayQuery::between(from, to).excluding(scene.entity(unit))
            })
            .collect();
        let hits = scene
            .queries()
            .raycast_batch(&rays, &BatchOptions::new().executor(executor));
        answers.fire.extend(
            hits.iter()
                .map(|hit| hit.as_ref().map(|h| (h.entity, h.distance))),
        );
        [nearest, cone, ms(started)]
    }

    /// The smallest batch that leaves one chunk, on the calling thread.
    pub fn sync(&self, scene: &Scene) -> [f64; 3] {
        let started = Instant::now();
        let (from, to) = scene.lane(0);
        let rays = [RayQuery::new(from, to - from, 1.0); QUERY_BATCH_CHUNK + 1];
        let hits = scene
            .queries()
            .raycast_batch(&rays, &BatchOptions::new().executor(&SerialExecutor));
        std::hint::black_box(hits);
        [0.0, 0.0, ms(started)]
    }
}
