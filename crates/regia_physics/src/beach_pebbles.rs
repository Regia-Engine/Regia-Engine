// SPDX-License-Identifier: MPL-2.0
//! Step cost of many loose beach pebbles (ADR-16534).
//!
//! The bundled pebble kit records hull volumes without vertex positions, and some of those hulls
//! overlap, so this timer does not spawn that kit. It builds `count` separated spheres of density
//! 2650 kg/m³, asleep on a fixed ground, wakes them with one impulse, then times rapier's
//! `PhysicsPipeline::step`. The percentiles describe that step. They are not a frame-time budget.

use std::time::Instant;

use rapier3d::dynamics::{IntegrationParameters, RigidBodyBuilder};
use rapier3d::geometry::ColliderBuilder;
use regia_core::math::Vec3;
use thiserror::Error;

use crate::convert::to_rapier_vec3;
use crate::world::PhysicsWorld;

/// Sphere radius of one cost pebble, meters.
pub const PEBBLE_RADIUS_M: f32 = 0.04;

/// Center spacing, meters. Wider than two radii, so the spheres do not start overlapping.
pub const PEBBLE_SPACING_M: f32 = 0.16;

/// Density of the cost pebbles, kg/m³.
pub const PEBBLE_DENSITY: f32 = 2650.0;

/// Fixed step, seconds.
pub const PEBBLE_DT: f32 = 1.0 / 60.0;

/// Counts the beach-lab scenario reports.
pub const PEBBLE_COST_COUNTS: [u32; 3] = [100, 500, 2000];

/// Most steps one call will time.
pub const PEBBLE_COST_MAX_STEPS: u32 = 64;

/// Least and most spheres [`pebble_step_cost`] will build.
pub const PEBBLE_COUNT_RANGE: std::ops::RangeInclusive<u32> = 1..=2000;

/// Why a pebble-cost call was refused.
#[derive(Debug, Error, PartialEq)]
pub enum PebbleCostError {
    /// `count` is outside [`PEBBLE_COUNT_RANGE`].
    #[error("pebble count {0} is outside 1..=2000")]
    Count(u32),
    /// `steps` is outside 1..=64 ([`PEBBLE_COST_MAX_STEPS`]).
    #[error("pebble steps {0} is outside 1..=64")]
    Steps(u32),
}

/// Timed steps of one pebble count.
#[derive(Debug, Clone, PartialEq)]
pub struct PebbleStepReport {
    /// Dynamic spheres.
    pub count: u32,
    /// Timed steps.
    pub steps: u32,
    /// Dynamic spheres asleep before the impulse.
    pub asleep_at_spawn: u32,
    /// Dynamic spheres awake after the impulse and before the timed steps.
    pub awake_after_impulse: u32,
    /// Upper median of the step times, milliseconds.
    pub p50_ms: f64,
    /// 95th percentile of the step times, milliseconds. At least `p50_ms`.
    pub p95_ms: f64,
    /// One entry per timed step, milliseconds, in step order.
    pub step_ms: Vec<f64>,
}

/// Builds `count` sleeping spheres, wakes them, and times `steps` pipeline steps.
///
/// # Errors
///
/// [`PebbleCostError`] when `count` or `steps` is outside its range.
pub fn pebble_step_cost(count: u32, steps: u32) -> Result<PebbleStepReport, PebbleCostError> {
    if !PEBBLE_COUNT_RANGE.contains(&count) {
        return Err(PebbleCostError::Count(count));
    }
    if steps == 0 || steps > PEBBLE_COST_MAX_STEPS {
        return Err(PebbleCostError::Steps(steps));
    }
    let _span = tracing::info_span!("beach_pebble_step", count, steps).entered();
    let mut physics = spawn_pebbles(count);
    let asleep_at_spawn = count_dynamic(&physics, true);
    wake(&mut physics);
    let awake_after_impulse = count_dynamic(&physics, false);
    let mut step_ms = Vec::with_capacity(steps as usize);
    for _ in 0..steps {
        let started = Instant::now();
        step_once(&mut physics);
        step_ms.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let mut sorted = step_ms.clone();
    sorted.sort_by(f64::total_cmp);
    Ok(PebbleStepReport {
        count,
        steps,
        asleep_at_spawn,
        awake_after_impulse,
        p50_ms: percentile(&sorted, 50),
        p95_ms: percentile(&sorted, 95),
        step_ms,
    })
}

/// `true` when the report has the requested counts, finite times, and `p95 >= p50`.
#[must_use]
pub fn pebble_step_ok(report: &PebbleStepReport) -> bool {
    report.asleep_at_spawn == report.count
        && report.awake_after_impulse == report.count
        && report.step_ms.len() == report.steps as usize
        && report.step_ms.iter().all(|ms| ms.is_finite() && *ms >= 0.0)
        && report.p50_ms.is_finite()
        && report.p95_ms.is_finite()
        && report.p95_ms >= report.p50_ms
}

fn spawn_pebbles(count: u32) -> PhysicsWorld {
    let mut physics = PhysicsWorld::default();
    let ground = physics.bodies.insert(
        RigidBodyBuilder::fixed()
            .translation(to_rapier_vec3(Vec3::new(0.0, -0.5, 0.0)))
            .build(),
    );
    physics.colliders.insert_with_parent(
        ColliderBuilder::cuboid(40.0, 0.5, 40.0).build(),
        ground,
        &mut physics.bodies,
    );
    let side = (count as f32).sqrt().ceil() as u32;
    let side = side.max(1);
    let origin = (side - 1) as f32 * 0.5;
    for index in 0..count {
        let col = index % side;
        let row = index / side;
        let x = (col as f32 - origin) * PEBBLE_SPACING_M;
        let z = (row as f32 - origin) * PEBBLE_SPACING_M;
        let body = physics.bodies.insert(
            RigidBodyBuilder::dynamic()
                .translation(to_rapier_vec3(Vec3::new(x, PEBBLE_RADIUS_M + 0.02, z)))
                .sleeping(true)
                .build(),
        );
        physics.colliders.insert_with_parent(
            ColliderBuilder::ball(PEBBLE_RADIUS_M)
                .density(PEBBLE_DENSITY)
                .build(),
            body,
            &mut physics.bodies,
        );
    }
    physics
}

fn wake(physics: &mut PhysicsWorld) {
    let handles: Vec<_> = physics
        .bodies
        .iter()
        .filter(|(_, body)| body.is_dynamic())
        .map(|(handle, _)| handle)
        .collect();
    let impulse = to_rapier_vec3(Vec3::new(0.002, 0.0, 0.004));
    for handle in handles {
        if let Some(body) = physics.bodies.get_mut(handle) {
            body.apply_impulse(impulse, true);
        }
    }
}

fn count_dynamic(physics: &PhysicsWorld, sleeping: bool) -> u32 {
    physics
        .bodies
        .iter()
        .filter(|(_, body)| body.is_dynamic() && body.is_sleeping() == sleeping)
        .count() as u32
}

fn step_once(physics: &mut PhysicsWorld) {
    let integration = IntegrationParameters {
        dt: PEBBLE_DT,
        ..Default::default()
    };
    let PhysicsWorld {
        pipeline,
        islands,
        broad_phase,
        narrow_phase,
        bodies,
        colliders,
        impulse_joints,
        multibody_joints,
        soft_bodies,
        ccd_solver,
        ..
    } = physics;
    pipeline.step(
        to_rapier_vec3(Vec3::new(0.0, -9.81, 0.0)),
        &integration,
        islands,
        broad_phase,
        narrow_phase,
        bodies,
        colliders,
        impulse_joints,
        multibody_joints,
        soft_bodies,
        ccd_solver,
        &(),
        &(),
    );
}

fn percentile(sorted: &[f64], pct: u32) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let last = sorted.len() - 1;
    let index = if pct == 50 {
        sorted.len() / 2
    } else {
        (sorted.len() * (pct as usize) / 100).min(last)
    };
    sorted[index]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn four_pebbles_sleep_then_wake_and_percentiles_are_ordered() {
        let report = pebble_step_cost(4, 2).expect("cost");
        assert!(pebble_step_ok(&report), "{report:?}");
        assert_eq!(report.step_ms.len(), 2);
    }

    #[test]
    fn out_of_range_counts_and_steps_are_refused() {
        assert_eq!(pebble_step_cost(0, 1), Err(PebbleCostError::Count(0)));
        assert_eq!(pebble_step_cost(2001, 1), Err(PebbleCostError::Count(2001)));
        assert_eq!(pebble_step_cost(4, 0), Err(PebbleCostError::Steps(0)));
        assert_eq!(
            pebble_step_cost(4, PEBBLE_COST_MAX_STEPS + 1),
            Err(PebbleCostError::Steps(PEBBLE_COST_MAX_STEPS + 1))
        );
    }
}
