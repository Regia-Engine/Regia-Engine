// SPDX-License-Identifier: MPL-2.0
//! The acceptance run: a two-layer uniform that no training manifest can name, on an unseen body.

use regia_core::glam::Vec3;
use regia_physics::cloth::learned::contact::count_triangle_intersections;
use regia_physics::cloth::learned::guard::FaultCounters;
use serde::Serialize;

use super::body::Body;
use super::episode::{Episode, Iterated, Scene, SceneSettings};
use super::error::ClothTrainError;
use super::garments::{Garment, GarmentKind, GarmentSpec};
use super::motion::{Clip, ClipKind};

/// Settings of the acceptance run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct EvalConfig {
    /// Frames at 60 Hz.
    pub frames: u32,
    /// Substeps per frame.
    pub substeps: u32,
    /// Network iterations per substep.
    pub iterations: u32,
}

impl Default for EvalConfig {
    fn default() -> Self {
        Self {
            frames: 600,
            substeps: 4,
            iterations: 10,
        }
    }
}

/// Result of one acceptance run.
///
/// Potentials are means over all substeps in joules. Gravity and wind count from the inertial prediction
/// of the substep, so the prediction itself has only its elastic and contact energy.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvalReport {
    /// Motion of the body.
    pub motion: &'static str,
    /// Settings of the run.
    pub config: EvalConfig,
    /// Vertices of the garment.
    pub vertices: usize,
    /// Mean potential after the last iteration.
    pub potential: f64,
    /// Mean potential when every update is zero: free vertices stay where the substep began.
    pub zero_update_potential: f64,
    /// Mean potential at the inertial prediction.
    pub inertial_potential: f64,
    /// `1 - potential / zero_update_potential`.
    pub reduction: f64,
    /// `1 - potential / inertial_potential`.
    pub reduction_from_inertial: f64,
    /// Largest number of crossing triangle pairs in one frame.
    pub worst_intersections: u32,
    /// Frames with at least one crossing triangle pair.
    pub intersecting_frames: u32,
    /// Substeps reset because a value was not finite.
    pub nan_trips: u64,
    /// Substeps reset because the cloth moved or stretched too far.
    pub explosion_trips: u64,
}

impl EvalReport {
    /// Whether the run meets spec 55 § 11.13: potential at least 90 % below the zero-update baseline, no
    /// crossing triangles and no guard trip.
    #[must_use]
    pub fn accepted(&self) -> bool {
        self.reduction >= 0.9 && self.intersecting_frames == 0 && self.nan_trips + self.explosion_trips == 0
    }
}

/// The scene of the acceptance run for one motion.
///
/// # Errors
/// [`ClothTrainError::ConfigInvalid`] when the garment cannot be generated.
pub fn held_out_scene(motion: ClipKind, config: &EvalConfig) -> Result<Scene, ClothTrainError> {
    let body = Body::new(1.03, 0.97);
    let garment = Garment::generate(&GarmentSpec::new(GarmentKind::CrewUniform), &body)?;
    let settings = SceneSettings {
        dt: 1.0 / (60.0 * f64::from(config.substeps.max(1))),
        iterations: config.iterations,
        self_contact: true,
    };
    Scene::new(body, garment, Clip::new(motion), settings)
}

/// Simulates the held-out garment with the network `params`.
///
/// # Errors
/// [`ClothTrainError::ConfigInvalid`] for a setting of zero, [`ClothTrainError::Cloth`] when the energy
/// refuses the garment.
pub fn evaluate(params: &[f64], motion: ClipKind, config: EvalConfig) -> Result<EvalReport, ClothTrainError> {
    if config.frames == 0 || config.substeps == 0 || !(1..=30).contains(&config.iterations) {
        return Err(ClothTrainError::ConfigInvalid(
            "frames and substeps must be positive and iterations in 1..=30".to_owned(),
        ));
    }
    let mut episode = Episode::start(held_out_scene(motion, &config)?, [0; 3], u32::MAX);
    let triangles = episode.scene.triangles();
    let stitches: Vec<[u32; 2]> = episode.scene.mesh.stitches.iter().map(|s| [s.u, s.v]).collect();
    let mut counters = FaultCounters::default();
    let mut sums = [0.0; 3];
    let (mut worst, mut crossing_frames) = (0, 0);
    for _ in 0..config.frames {
        for _ in 0..config.substeps {
            let sample = substep(&mut episode, params, &mut counters)?;
            for (sum, value) in sums.iter_mut().zip(sample) {
                *sum += value;
            }
        }
        let positions: Vec<Vec3> = episode.frame_positions().iter().map(|p| p.as_vec3()).collect();
        let crossings = count_triangle_intersections(&positions, &triangles, &stitches);
        worst = worst.max(crossings);
        crossing_frames += u32::from(crossings > 0);
    }
    let count = f64::from(config.frames) * f64::from(config.substeps);
    let [potential, zero_update_potential, inertial_potential] = sums.map(|s| s / count);
    Ok(EvalReport {
        motion: motion.name(),
        config,
        vertices: episode.scene.rest.len(),
        potential,
        zero_update_potential,
        inertial_potential,
        reduction: 1.0 - potential / zero_update_potential,
        reduction_from_inertial: 1.0 - potential / inertial_potential,
        worst_intersections: worst,
        intersecting_frames: crossing_frames,
        nan_trips: counters.nan_faults,
        explosion_trips: counters.explosion_faults,
    })
}

/// Runs one substep; returns the potential after it, with zero updates and at the inertial prediction.
fn substep(
    episode: &mut Episode,
    params: &[f64],
    counters: &mut FaultCounters,
) -> Result<[f64; 3], ClothTrainError> {
    let start = episode.state.x.clone();
    let mut inertial = episode.x_inertial().to_vec();
    for ((x, held), vertex) in inertial.iter_mut().zip(&start).zip(&episode.scene.mesh.vertices) {
        if vertex.pin {
            *x = *held;
        }
    }
    let zero_update = episode.potential(&start, &start)?.0;
    let at_inertial = episode.potential(&inertial, &start)?.0;
    let iterations = episode.scene.iterations;
    for k in 0..iterations {
        if k + 1 == iterations {
            // The last iteration also starts the next substep, so its result is measured before that.
            let (outcome, potential) = episode.iterate_measured(params)?;
            if let Iterated::Accepted { .. } = outcome {
                return Ok([potential, zero_update, at_inertial]);
            }
            return Ok([
                refuse(episode, counters, outcome, zero_update),
                zero_update,
                at_inertial,
            ]);
        }
        let outcome = episode.iterate(params, None)?;
        if let Iterated::Refused(_) = outcome {
            return Ok([
                refuse(episode, counters, outcome, zero_update),
                zero_update,
                at_inertial,
            ]);
        }
    }
    Ok([zero_update, zero_update, at_inertial])
}

/// Counts a guard trip and resets the garment. A refused substep counts with its zero-update potential.
fn refuse(episode: &mut Episode, counters: &mut FaultCounters, outcome: Iterated, potential: f64) -> f64 {
    if let Iterated::Refused(fault) = outcome {
        counters.record(fault);
        episode.reset_to_pose();
    }
    potential
}
