// SPDX-License-Identifier: MPL-2.0
//! Bench-only timer for a raw rapier3d `PhysicsPipeline::step` of a box grid (ADR-15726).
//!
//! The product facade always steps the Regia solver. This module lets
//! `solver_baseline --engine rapier` time rapier3d for the speed gate without a cargo
//! feature that selects a stepper. It calls the public rapier3d pipeline (Apache-2.0)
//! and does not run the facade, vehicles or ragdolls.

use std::time::Instant;

use rapier3d::dynamics::{
    CCDSolver, ImpulseJointSet, IntegrationParameters, IslandManager, MultibodyJointSet, RigidBodyBuilder,
    RigidBodySet, SoftBodySet,
};
use rapier3d::geometry::{BroadPhaseBvh, ColliderBuilder, ColliderSet, NarrowPhase};
use rapier3d::math::Vector;
use rapier3d::pipeline::PhysicsPipeline;

/// Fixed step of the rapier column, the engine default of 60 Hz.
pub const DT: f32 = 1.0 / 60.0;

/// Which column `solver_baseline` times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    /// The Regia solver through the facade. This is the product path.
    PhysV2,
    /// A raw rapier3d pipeline on a box grid. Not a product stepper.
    Rapier,
}

impl Engine {
    /// `phys_v2` or `rapier`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "phys_v2" => Some(Self::PhysV2),
            "rapier" => Some(Self::Rapier),
            _ => None,
        }
    }

    /// The `backend=` text and the JSON `backend` field.
    pub fn label(self) -> &'static str {
        match self {
            Self::PhysV2 => "phys_v2 (Regia solver)",
            Self::Rapier => "rapier3d pipeline (bench column)",
        }
    }
}

/// One timed rapier box grid.
#[derive(Debug, Clone)]
pub struct GridReport {
    /// Rigid bodies after the build, the ground plate included.
    pub bodies: usize,
    /// Pipeline steps recorded in [`Self::step_ms`].
    pub steps: u64,
    /// Wall time of each `PhysicsPipeline::step`, in milliseconds, in step order.
    pub step_ms: Vec<f64>,
    /// Every body translation is finite.
    pub finite: bool,
}

/// The rapier grid for a facade scene name: report label and dynamic box count.
///
/// `boxes_2k` times 1_000 boxes and `boxes_20k` times 10_000. Other scenes are not timed.
pub fn grid_for(scene: &str) -> Option<(&'static str, u32)> {
    match scene {
        "boxes_2k" => Some(("boxes_1k", 1_000)),
        "boxes_20k" => Some(("boxes_10k", 10_000)),
        _ => None,
    }
}

/// Scenes that exist only on the facade (ragdolls and the vehicle lot).
pub fn facade_only(scene: &str) -> bool {
    matches!(scene, "ragdoll_pile_100" | "ragdoll_impact_20" | "vehicle_lot_40")
}

/// Why `--engine rapier` skips `scene`, or `None` when that scene times a box grid.
pub fn skip_reason(scene: &str) -> Option<&'static str> {
    if grid_for(scene).is_some() {
        return None;
    }
    if facade_only(scene) {
        Some("the rapier column times box grids (1k, 10k) only (facade-only scene)")
    } else {
        Some("the rapier column times box grids (1k, 10k) only")
    }
}

/// Nearest-rank percentile of the finite samples. `p` is 0 to 1. Empty input is NaN.
pub fn percentile(samples: &[f64], p: f64) -> f64 {
    let mut finite: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
    if finite.is_empty() {
        return f64::NAN;
    }
    finite.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let last = finite.len() - 1;
    let index = (p.clamp(0.0, 1.0) * last as f64).round() as usize;
    finite[index.min(last)]
}

/// Steps `count` dynamic unit cubes on a fixed ground for `steps` pipeline steps.
///
/// Each cube is a cuboid of half-extents 0.5 m, sleep disabled, spawned just above the
/// ground. The ground is a fixed cuboid. Records the wall time of each
/// `PhysicsPipeline::step` and whether every translation stayed finite. Does not
/// check how long a step took.
pub fn step_box_grid(count: u32, steps: u32) -> GridReport {
    let mut bodies = RigidBodySet::new();
    let mut colliders = ColliderSet::new();
    let side = (count as f32).sqrt().ceil() as u32;
    let side = side.max(1);
    let span = side as f32 * 1.2 + 4.0;
    let ground = bodies.insert(
        RigidBodyBuilder::fixed()
            .translation(Vector::new(0.0, -0.5, 0.0))
            .build(),
    );
    colliders.insert_with_parent(
        ColliderBuilder::cuboid(span, 0.5, span).build(),
        ground,
        &mut bodies,
    );
    for i in 0..count {
        let x = (i % side) as f32 * 1.2;
        let z = ((i / side) % side) as f32 * 1.2;
        let y = 1.5 + (i / (side * side)) as f32 * 1.2;
        let body = bodies.insert(
            RigidBodyBuilder::dynamic()
                .translation(Vector::new(x, y, z))
                .can_sleep(false)
                .build(),
        );
        colliders.insert_with_parent(ColliderBuilder::cuboid(0.5, 0.5, 0.5).build(), body, &mut bodies);
    }

    let mut pipeline = PhysicsPipeline::new();
    let mut islands = IslandManager::new();
    let mut broad_phase = BroadPhaseBvh::new();
    let mut narrow_phase = NarrowPhase::new();
    let mut impulse_joints = ImpulseJointSet::new();
    let mut multibody_joints = MultibodyJointSet::new();
    let mut soft_bodies = SoftBodySet::new();
    let mut ccd_solver = CCDSolver::new();
    let integration = IntegrationParameters {
        dt: DT,
        ..Default::default()
    };
    let gravity = Vector::new(0.0, -9.81, 0.0);
    let mut step_ms = Vec::with_capacity(steps as usize);
    for _ in 0..steps {
        let start = Instant::now();
        pipeline.step(
            gravity,
            &integration,
            &mut islands,
            &mut broad_phase,
            &mut narrow_phase,
            &mut bodies,
            &mut colliders,
            &mut impulse_joints,
            &mut multibody_joints,
            &mut soft_bodies,
            &mut ccd_solver,
            &(),
            &(),
        );
        step_ms.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let finite = bodies.iter().all(|(_, body)| {
        let t = body.translation();
        t.x.is_finite() && t.y.is_finite() && t.z.is_finite()
    });
    GridReport {
        bodies: bodies.len(),
        steps: u64::from(steps),
        step_ms,
        finite,
    }
}

/// One JSON object for a timed grid. `p50` and `p99` are milliseconds.
pub fn grid_json(label: &str, report: &GridReport, p50: f64, p99: f64) -> String {
    format!(
        "{{\"scene\": \"{label}\", \"bodies\": {}, \"steps\": {}, \"finite\": {}, \"step_ms\": {{\"p50\": {}, \"p99\": {}}}}}",
        report.bodies,
        report.steps,
        report.finite,
        json_ms(p50),
        json_ms(p99),
    )
}

fn json_ms(value: f64) -> String {
    if value.is_finite() {
        format!("{value:.6}")
    } else {
        "null".to_owned()
    }
}
