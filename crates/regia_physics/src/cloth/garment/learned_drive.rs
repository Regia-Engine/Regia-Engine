// SPDX-License-Identifier: MPL-2.0
//! Runs one garment on the learned solver (spec 55 §§ 11.6, 11.7).
//!
//! The driver turns a fixed step into learned substeps: the pose targets move linearly from the
//! last step's to this one's, wind acts as a nodal force from the last known positions, and the part
//! of the body's own motion that `inertia_scale` hides is taken out as a force. Positions and
//! velocities come back to the CPU, where the XPBD solver of the same garment keeps them, so a
//! change of solver continues from the state that was shown.

use regia_core::math::{Isometry, Vec3};

use super::super::learned::guard::SolverFault;
use super::super::learned::solver::{CpuLearnedSolver, LearnedSolverParams, LearnedSolverStats};
use super::super::learned::weights::ClothNetWeights;
use super::super::learned::{LearnedEnergyMesh, LearnedEnergyParams};
use super::super::wind::{self, WindModel};
use super::super::{ClothConfig, ClothError, PoseTarget};
use super::build::BoundGarment;
use super::{GarmentError, LearnedClothParams};

#[cfg(feature = "cloth-gpu")]
use super::super::learned::solver::gpu::GpuLearnedSolver;

/// Fixed steps after a reset that run at double damping.
const SETTLE_STEPS: u32 = super::super::lod::SETTLE_STEPS;
/// Estimated milliseconds per million `triangles x iterations x substeps`, for a device without
/// timestamp queries. Not a measurement: it only ranks garments and keeps the budget finite.
const COST_MS_PER_MILLION: f32 = 12.0;

/// Estimated GPU milliseconds of `iterations` iterations of the learned solver over `triangles`
/// triangles, for a budget that has no measurement yet. It ranks garments; it is not a measurement.
#[must_use]
pub fn estimated_ms(triangles: usize, iterations: u32) -> f32 {
    triangles as f32 * iterations as f32 * 1.0e-6 * COST_MS_PER_MILLION
}

/// What runs the learned solver.
#[derive(Debug, Clone)]
pub enum LearnedDevice {
    /// The double-precision reference on the CPU: exact and slow, for tests and tools without a
    /// graphics device.
    Reference,
    /// A graphics device.
    #[cfg(feature = "cloth-gpu")]
    Gpu {
        /// The device.
        device: wgpu::Device,
        /// Its queue.
        queue: wgpu::Queue,
        /// How positions come back.
        readback: LearnedReadback,
    },
}

/// When the positions of a graphics device reach the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LearnedReadback {
    /// Every step waits for its own result, so the same input gives the same frames.
    Wait,
    /// The last result that arrived is shown, one or two frames old; nothing waits.
    #[default]
    Latest,
}

impl LearnedDevice {
    /// Whether the device has the limits the learned solver needs.
    ///
    /// # Errors
    /// The limit that is too small, in words.
    pub fn check(&self) -> Result<(), String> {
        match self {
            Self::Reference => Ok(()),
            #[cfg(feature = "cloth-gpu")]
            Self::Gpu { device, .. } => {
                super::super::learned::gpu_energy::check_device_limits(device).map_err(|e| e.to_string())
            }
        }
    }
}

#[derive(Debug)]
enum Backend {
    Reference(Box<CpuLearnedSolver>),
    #[cfg(feature = "cloth-gpu")]
    Gpu {
        solver: Box<GpuLearnedSolver>,
        device: wgpu::Device,
        queue: wgpu::Queue,
        readback: LearnedReadback,
    },
}

/// The motion of one fixed step.
#[derive(Debug, Clone, Copy)]
pub(in crate::cloth) struct StepInput<'a> {
    pub from: &'a [PoseTarget],
    pub to: &'a [PoseTarget],
    /// Root transform one step before `from`, at `from` and at `to`.
    pub roots: [Isometry; 3],
    pub wind: Vec3,
    pub wind_model: WindModel,
    pub air_density: f32,
}

/// One garment on the learned solver.
#[derive(Debug)]
pub(in crate::cloth) struct LearnedGarment {
    backend: Backend,
    params: LearnedClothParams,
    triangles: Vec<[u32; 3]>,
    /// Mass per vertex, 0 for a pinned one.
    mass: Vec<f32>,
    /// Whether the targets' normals bound the cloth, so the constraints change every step.
    follows_normals: bool,
    constrained: bool,
    substeps: u32,
    time_step: f32,
    iterations: u32,
    settle_left: u32,
    /// The effort last given to the backend.
    applied: (u32, f32),
    positions: Vec<Vec3>,
    velocities: Vec<Vec3>,
    stats: LearnedSolverStats,
    /// Faults already reported.
    faults_seen: u64,
    /// GPU time of one substep in milliseconds, when the device measures it.
    substep_ms: Option<f32>,
    targets: Vec<Vec3>,
    forces: Vec<Vec3>,
}

impl LearnedGarment {
    /// Puts `garment` on the solver at `positions` (one per particle) with fixed steps of
    /// `time_step`.
    pub fn new(
        garment: &BoundGarment,
        weights: &ClothNetWeights,
        device: &LearnedDevice,
        time_step: f32,
        positions: &[Vec3],
    ) -> Result<Self, GarmentError> {
        let fail = |reason: String| GarmentError::AssetInvalid {
            reason: format!("learned solver: {reason}"),
        };
        let params = *garment.learned_params();
        // The authored `dt` rounds to a whole number of substeps per fixed step.
        let substeps = (time_step / params.dt)
            .round()
            .clamp(1.0, params.max_substeps_per_frame.max(1) as f32) as u32;
        let mesh: LearnedEnergyMesh = garment.learned_mesh();
        let solver_params = LearnedSolverParams {
            energy: LearnedEnergyParams {
                dt: time_step / substeps as f32,
                gravity: ClothConfig::default().gravity * params.gravity_scale,
                attach_stiffness: params.attach_stiffness,
                // The driver scales the wind it adds, the forces below carry more than wind.
                wind_scale: 1.0,
            },
            iterations: params.iterations,
            damping: params.damping,
            dat: params.dat,
            query_radius: params.query_radius,
            gamma: params.gamma,
        };
        let attachments = garment.learned_attachments();
        let backend = match device {
            LearnedDevice::Reference => {
                let mut solver = CpuLearnedSolver::new(&mesh, weights, solver_params, positions)
                    .map_err(|e| fail(e.to_string()))?;
                if !attachments.is_empty() {
                    solver
                        .set_attachments(&attachments)
                        .map_err(|e| fail(e.to_string()))?;
                }
                Backend::Reference(Box::new(solver))
            }
            #[cfg(feature = "cloth-gpu")]
            LearnedDevice::Gpu {
                device,
                queue,
                readback,
            } => {
                let mut solver =
                    GpuLearnedSolver::new(device, queue, &mesh, weights, solver_params, positions)
                        .map_err(|e| fail(e.to_string()))?;
                if !attachments.is_empty() {
                    solver
                        .set_attachments(queue, &attachments)
                        .map_err(|e| fail(e.to_string()))?;
                }
                Backend::Gpu {
                    solver: Box::new(solver),
                    device: device.clone(),
                    queue: queue.clone(),
                    readback: *readback,
                }
            }
        };
        Ok(Self {
            backend,
            params,
            triangles: mesh.triangles.iter().map(|t| t.indices).collect(),
            mass: mesh
                .vertices
                .iter()
                .map(|v| if v.pin { 0.0 } else { v.mass })
                .collect(),
            follows_normals: garment.has_standoff(),
            constrained: false,
            substeps,
            time_step,
            iterations: params.iterations,
            settle_left: 0,
            applied: (params.iterations, params.damping),
            positions: positions.to_vec(),
            velocities: vec![Vec3::ZERO; positions.len()],
            stats: LearnedSolverStats::default(),
            faults_seen: 0,
            substep_ms: None,
            targets: Vec::with_capacity(positions.len()),
            forces: Vec::with_capacity(positions.len()),
        })
    }

    pub fn positions(&self) -> &[Vec3] {
        &self.positions
    }

    pub fn velocities(&self) -> &[Vec3] {
        &self.velocities
    }

    pub fn stats(&self) -> &LearnedSolverStats {
        &self.stats
    }

    pub fn iterations(&self) -> u32 {
        self.iterations
    }

    /// Iterations per substep from the next step on, between the garment's `min_iterations` and
    /// `iterations` unless `exact`.
    pub fn set_iterations(&mut self, iterations: u32, exact: bool) {
        let max = super::super::learned::solver::MAX_SOLVER_ITERATIONS;
        self.iterations = if exact {
            iterations.clamp(1, max)
        } else {
            iterations.clamp(
                self.params.min_iterations,
                self.params.iterations.max(self.params.min_iterations),
            )
        };
    }

    /// GPU milliseconds of one fixed step: measured where the device can, else from the cost model.
    /// 0 for the CPU reference.
    pub fn step_ms(&self) -> f32 {
        match (&self.backend, self.substep_ms) {
            (Backend::Reference(_), _) => 0.0,
            #[cfg(feature = "cloth-gpu")]
            (Backend::Gpu { .. }, Some(ms)) => ms * self.substeps as f32,
            #[cfg(feature = "cloth-gpu")]
            (Backend::Gpu { .. }, None) => {
                estimated_ms(self.triangles.len(), self.iterations * self.substeps)
            }
        }
    }

    /// Whether [`Self::step_ms`] is a measurement.
    pub fn measured(&self) -> bool {
        self.substep_ms.is_some()
    }

    /// Continues from the given state. `settle` runs the next steps at double damping.
    pub fn set_state(
        &mut self,
        positions: &[Vec3],
        velocities: &[Vec3],
        settle: bool,
    ) -> Result<(), ClothError> {
        self.positions.clear();
        self.positions.extend_from_slice(positions);
        self.velocities.clear();
        self.velocities.extend_from_slice(velocities);
        if settle {
            self.settle_left = SETTLE_STEPS;
        }
        match &mut self.backend {
            Backend::Reference(solver) => solver.set_state(positions, velocities),
            #[cfg(feature = "cloth-gpu")]
            Backend::Gpu { solver, queue, .. } => solver.set_state(queue, positions, velocities),
        }
        .map_err(backend_error)
    }

    /// Makes the next substep see a position that is not a number, as a broken state would.
    pub fn poison(&mut self) -> Result<(), ClothError> {
        match &mut self.backend {
            Backend::Reference(solver) => {
                solver.set_position(0, glam::DVec3::NAN);
                Ok(())
            }
            #[cfg(feature = "cloth-gpu")]
            Backend::Gpu { solver, queue, .. } => solver
                .set_position(queue, 0, [f32::NAN; 3])
                .map_err(backend_error),
        }
    }

    /// Runs one fixed step and returns the fault the guard found in the results that arrived.
    pub fn fixed_step(
        &mut self,
        garment: &BoundGarment,
        input: &StepInput<'_>,
    ) -> Result<Option<SolverFault>, ClothError> {
        let _span = tracing::debug_span!("cloth_learned_step", substeps = self.substeps).entered();
        let damping = if self.settle_left > 0 {
            2.0 * self.params.damping
        } else {
            self.params.damping
        };
        self.settle_left = self.settle_left.saturating_sub(1);
        if self.applied != (self.iterations, damping) {
            match &mut self.backend {
                Backend::Reference(solver) => solver.set_effort(self.iterations, damping),
                #[cfg(feature = "cloth-gpu")]
                Backend::Gpu { solver, queue, .. } => solver.set_effort(queue, self.iterations, damping),
            }
            .map_err(backend_error)?;
            self.applied = (self.iterations, damping);
        }
        if self.follows_normals || !self.constrained {
            let constraints = garment.learned_constraints(input.to);
            match &mut self.backend {
                Backend::Reference(solver) => solver.set_constraints(&constraints),
                #[cfg(feature = "cloth-gpu")]
                Backend::Gpu { solver, queue, .. } => solver.set_constraints(queue, &constraints),
            }
            .map_err(backend_error)?;
            self.constrained = true;
        }
        self.gather_forces(input);
        let mut fault = None;
        for k in 1..=self.substeps {
            let t = k as f32 / self.substeps as f32;
            self.targets.clear();
            self.targets.extend(input.from.iter().zip(input.to).map(|(a, b)| {
                if k == self.substeps {
                    b.position
                } else {
                    a.position + (b.position - a.position) * t
                }
            }));
            match &mut self.backend {
                Backend::Reference(solver) => {
                    fault = fault.or(solver.step(&self.targets, &self.forces).map_err(backend_error)?);
                }
                #[cfg(feature = "cloth-gpu")]
                Backend::Gpu {
                    solver,
                    device,
                    queue,
                    ..
                } => solver
                    .step(device, queue, &self.targets, &self.forces)
                    .map_err(backend_error)?,
            }
        }
        self.collect()?;
        // Always taken, so a fault that `step` returned does not count as new on a later step.
        let counted = self.new_fault();
        Ok(fault.or(counted))
    }

    /// Takes over the newest results. With [`LearnedReadback::Latest`] this also starts the next
    /// copy.
    fn collect(&mut self) -> Result<(), ClothError> {
        match &mut self.backend {
            Backend::Reference(solver) => {
                for (out, p) in self.positions.iter_mut().zip(solver.positions()) {
                    *out = p.as_vec3();
                }
                for (out, v) in self.velocities.iter_mut().zip(solver.velocities()) {
                    *out = v.as_vec3();
                }
                self.stats = solver.stats();
            }
            #[cfg(feature = "cloth-gpu")]
            Backend::Gpu {
                solver,
                device,
                queue,
                readback,
            } => {
                let snapshot = match readback {
                    LearnedReadback::Wait => {
                        Some(solver.read_snapshot(device, queue).map_err(backend_error)?)
                    }
                    LearnedReadback::Latest => {
                        let arrived = solver.poll_snapshot(device).map_err(backend_error)?;
                        solver.request_snapshot(device, queue);
                        arrived.map(|(snapshot, ms)| {
                            self.substep_ms = ms.or(self.substep_ms);
                            snapshot
                        })
                    }
                };
                if let Some(snapshot) = snapshot {
                    // The guard replaced a faulted state on the device; a copy that still is not
                    // finite is never shown.
                    let finite = |values: &[[f32; 3]]| values.iter().flatten().all(|v| v.is_finite());
                    if finite(&snapshot.positions) && finite(&snapshot.velocities) {
                        for (out, p) in self.positions.iter_mut().zip(&snapshot.positions) {
                            *out = Vec3::from_array(*p);
                        }
                        for (out, v) in self.velocities.iter_mut().zip(&snapshot.velocities) {
                            *out = Vec3::from_array(*v);
                        }
                    }
                    self.stats = snapshot.stats;
                }
            }
        }
        Ok(())
    }

    fn new_fault(&mut self) -> Option<SolverFault> {
        let faults = self.stats.nan_faults + self.stats.explosion_faults;
        if faults <= self.faults_seen {
            self.faults_seen = faults;
            return None;
        }
        self.faults_seen = faults;
        Some(self.stats.last_fault.unwrap_or(SolverFault::NonFinite))
    }

    /// Nodal force of the wind and of the body motion the cloth does not feel.
    fn gather_forces(&mut self, input: &StepInput<'_>) {
        self.forces.clear();
        self.forces.resize(self.positions.len(), Vec3::ZERO);
        if input.wind != Vec3::ZERO && self.params.wind_scale > 0.0 {
            match input.wind_model {
                WindModel::Push { gain } => {
                    for (f, &m) in self.forces.iter_mut().zip(&self.mass) {
                        *f = input.wind * (gain * m * self.params.wind_scale);
                    }
                }
                WindModel::Aerodynamic { drag, lift } => {
                    for t in &self.triangles {
                        let ids = t.map(|i| i as usize);
                        let force = wind::triangle_force(
                            ids.map(|i| self.positions[i]),
                            ids.map(|i| self.velocities[i]),
                            input.wind,
                            input.air_density,
                            drag,
                            lift,
                        ) * self.params.wind_scale;
                        for i in ids {
                            self.forces[i] += force;
                        }
                    }
                }
            }
        }
        // In the frame of the body the cloth feels `inertia_scale` of the body's acceleration: the
        // rest is given to every vertex as a force, so the cloth keeps up without lagging.
        let hidden = 1.0 - self.params.inertia_scale;
        let [before, from, to] = input.roots;
        if hidden > 0.0 && (before != from || from != to) {
            let (back, forth) = (from.inverse(), to);
            let per_step2 = hidden / (self.time_step * self.time_step);
            for ((f, &p), &m) in self.forces.iter_mut().zip(&self.positions).zip(&self.mass) {
                let local = back.transform_point(p);
                let moved = forth.transform_point(local) - p;
                let moved_before = p - before.transform_point(local);
                *f += (moved - moved_before) * (m * per_step2);
            }
        }
    }
}

fn backend_error(error: impl std::fmt::Display) -> ClothError {
    ClothError::Backend {
        reason: error.to_string(),
    }
}
