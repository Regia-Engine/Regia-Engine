// SPDX-License-Identifier: MPL-2.0
//! The learned cloth solver loop (spec 55 § 11.2): gradient, network, constrain, truncate, accept.
//!
//! One substep predicts the inertial position, then runs a fixed number of iterations. Each
//! iteration evaluates the gradient of the incremental potential, asks the network for a step
//! direction per vertex and a log-scale increment per axis, clamps the log scale to
//! `[-20, ln(truncation_radius)]`, applies the pose constraints, truncates the move to a ball
//! around the reference position, and commits the candidate only while no fault flag is raised.
//! The substep ends with the damped velocity, or with the guard reset of [`super::guard`].
//!
//! Contact is not part of this loop yet: the truncation uses the reference ball alone, with the
//! contact step fraction fixed at one.
//!
//! - [`CpuLearnedSolver`] is the `f64` reference loop, used by tests and tools without a GPU.
//! - `gpu::GpuLearnedSolver` (feature `cloth-gpu`) runs a whole substep in one submission with
//!   no readback.
//! - [`replay_digest`] hashes positions, velocities and the step counter for replays on one
//!   device. Learned cloth is cosmetic: this digest never enters the simulation state digest.

use glam::{DVec3, Vec3};
use thiserror::Error;

use super::guard::{
    FaultCounters, GpuGuardTriangle, MAX_SUBSTEP_DISPLACEMENT, SolverFault, all_finite, check_edges,
    classify_flags, guard_triangles,
};
use super::net::{NetGraph, NetInputs, forward_reference};
use super::ref_energy::evaluate_total_energy_f64;
use super::weights::ClothNetWeights;
use super::{
    DEFAULT_DAT_GAMMA, DEFAULT_QUERY_RADIUS, FLAG_EXPLOSION, FLAG_NON_FINITE, FLAG_REFRESH_NEEDED,
    LearnedEnergyError, LearnedEnergyMesh, LearnedEnergyParams, MIN_LOG_SCALE, MIN_VERTEX_MASS,
};

/// Default iteration count per substep.
pub const DEFAULT_MAX_ITERATIONS: u32 = 10;
/// Default lower bound of the iteration count when a caller adapts it between substeps.
pub const DEFAULT_MIN_ITERATIONS: u32 = 5;
/// Largest iteration count per substep.
pub const MAX_SOLVER_ITERATIONS: u32 = 30;
/// Speed in m/s below which the velocity at the end of a substep is set to zero.
pub const VELOCITY_REST_EPS: f32 = 1.0e-12;

/// Parameters of the solver loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LearnedSolverParams {
    /// Substep size, gravity, attachment stiffness and wind scale of the potential.
    pub energy: LearnedEnergyParams,
    /// Iterations per substep, `1..=30`.
    pub iterations: u32,
    /// Velocity damping rate in 1/s (`>= 0`); the velocity is scaled by `exp(-damping * dt)`.
    pub damping: f32,
    /// Truncate each move to the ball around the reference position.
    pub dat: bool,
    /// Contact query radius in meters (`> 0`).
    pub query_radius: f32,
    /// Truncation safety factor in `(0, 1]`.
    pub gamma: f32,
}

impl Default for LearnedSolverParams {
    fn default() -> Self {
        Self {
            energy: LearnedEnergyParams::default(),
            iterations: DEFAULT_MAX_ITERATIONS,
            damping: 0.0,
            dat: true,
            query_radius: DEFAULT_QUERY_RADIUS,
            gamma: DEFAULT_DAT_GAMMA,
        }
    }
}

impl LearnedSolverParams {
    /// Radius in meters of the ball around the reference position that one move may not leave:
    /// `0.5 * gamma * query_radius`.
    #[must_use]
    pub fn truncation_radius(&self) -> f32 {
        0.5 * self.gamma * self.query_radius
    }

    /// Distance in meters from the reference position at which the reference is refreshed:
    /// `0.8 * truncation_radius`.
    #[must_use]
    pub fn refresh_radius(&self) -> f32 {
        0.8 * self.truncation_radius()
    }

    /// Upper clamp of the log scale: `ln(truncation_radius)`, so one update never exceeds the
    /// truncation radius per axis.
    #[must_use]
    pub fn log_scale_cap(&self) -> f32 {
        self.truncation_radius().ln()
    }

    /// Checks every field.
    ///
    /// # Errors
    /// Returns [`LearnedSolverError::Invalid`] naming the first field out of range.
    pub fn validate(&self) -> Result<(), LearnedSolverError> {
        if !self.energy.dt.is_finite() || self.energy.dt <= 0.0 {
            return Err(LearnedSolverError::Invalid(format!(
                "dt must be finite and positive, got {}",
                self.energy.dt
            )));
        }
        if self.iterations == 0 || self.iterations > MAX_SOLVER_ITERATIONS {
            return Err(LearnedSolverError::Invalid(format!(
                "iterations must be in 1..={MAX_SOLVER_ITERATIONS}, got {}",
                self.iterations
            )));
        }
        if !self.damping.is_finite() || self.damping < 0.0 {
            return Err(LearnedSolverError::Invalid(format!(
                "damping must be finite and not negative, got {}",
                self.damping
            )));
        }
        if !self.query_radius.is_finite() || self.query_radius <= 0.0 {
            return Err(LearnedSolverError::Invalid(format!(
                "query_radius must be finite and positive, got {}",
                self.query_radius
            )));
        }
        if !self.gamma.is_finite() || self.gamma <= 0.0 || self.gamma > 1.0 {
            return Err(LearnedSolverError::Invalid(format!(
                "gamma must be in (0, 1], got {}",
                self.gamma
            )));
        }
        Ok(())
    }
}

/// Pose constraints of one vertex, relative to its pose target.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LearnedVertexConstraint {
    /// Largest distance in meters from the pose target; `None` leaves the vertex unbounded.
    pub reach: Option<f32>,
    /// Depth in meters the vertex may sink below the pose target along `normal`; `None` switches
    /// the half-space off.
    pub standoff: Option<f32>,
    /// Outward normal of the pose target; a zero vector switches the half-space off.
    pub normal: Vec3,
}

impl LearnedVertexConstraint {
    /// Packs this constraint into its GPU layout; a switched-off bound is stored as `-1`.
    #[must_use]
    pub fn to_gpu(self) -> GpuNetConstraint {
        GpuNetConstraint {
            reach_standoff: [
                self.reach.unwrap_or(-1.0),
                self.standoff.unwrap_or(-1.0),
                0.0,
                0.0,
            ],
            normal: [self.normal.x, self.normal.y, self.normal.z, 0.0],
        }
    }

    fn validate(&self, index: usize) -> Result<(), LearnedSolverError> {
        let bound_ok = |bound: Option<f32>| bound.is_none_or(|v| v.is_finite() && v >= 0.0);
        if !bound_ok(self.reach) || !bound_ok(self.standoff) || !self.normal.is_finite() {
            return Err(LearnedSolverError::Invalid(format!(
                "constraint {index} needs finite, non-negative bounds and a finite normal"
            )));
        }
        Ok(())
    }
}

/// Pose constraints of one vertex on the GPU (WGSL `NetConstraint`, 32 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuNetConstraint {
    /// Reach radius, stand-off depth (each negative when switched off), two unused lanes.
    pub reach_standoff: [f32; 4],
    /// Pose-target normal; the fourth lane is unused.
    pub normal: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<GpuNetConstraint>() == 32);

/// Substep anchors of one vertex on the GPU (WGSL `NetAnchors`, 32 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuNetAnchors {
    /// Position at the start of the substep; the fourth lane is unused.
    pub x_start: [f32; 4],
    /// Reference position of the truncation ball; the fourth lane is unused.
    pub x_ref: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<GpuNetAnchors>() == 32);

/// Candidate of one vertex for the current iteration on the GPU (WGSL `NetStepOut`, 32 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuNetStepOut {
    /// Constrained and truncated candidate position; the fourth lane is unused.
    pub x_next: [f32; 4],
    /// Scaled network update before constraints and truncation; the fourth lane is unused.
    pub update: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<GpuNetStepOut>() == 32);

/// Counters and last-substep results of one garment's solver.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LearnedSolverStats {
    /// Substeps run since the solver was created, faulted ones included.
    pub steps: u64,
    /// Iterations run in the last substep.
    pub iterations: u32,
    /// Root mean square of the free-vertex gradient at the last iteration of the last substep.
    pub residual: f32,
    /// Substeps that ended in a non-finite fault.
    pub nan_faults: u64,
    /// Substeps that ended in an explosion fault.
    pub explosion_faults: u64,
    /// Flag word of the last substep (`FLAG_NON_FINITE`, `FLAG_EXPLOSION`, `FLAG_ACCUM_CLAMPED`).
    pub last_flags: u32,
    /// Fault of the last substep, if the guard reset the garment.
    pub last_fault: Option<SolverFault>,
    /// Committed log scale per axis at the end of the last substep.
    pub log_scale: [f32; 3],
}

/// Errors of the learned solver that are not guard trips.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum LearnedSolverError {
    /// The mesh, a state slice or the device was rejected by the energy or network stage.
    #[error(transparent)]
    Energy(#[from] LearnedEnergyError),
    /// A parameter, constraint, pose target or vertex index is out of range.
    #[error("invalid learned cloth solver input: {0}")]
    Invalid(String),
}

impl LearnedSolverError {
    /// Stable error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Energy(inner) => inner.code(),
            Self::Invalid(_) => "cloth_solver_invalid",
        }
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a(hash: u64, bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(hash, |acc, byte| (acc ^ u64::from(*byte)).wrapping_mul(FNV_PRIME))
}

/// 64-bit FNV-1a digest of vertex positions, velocities (little-endian `f32` bytes, in that
/// order) and the step counter. Two runs of the same inputs on one device give the same digest;
/// different devices may not, and the value never enters the simulation state digest.
#[must_use]
pub fn replay_digest(positions: &[[f32; 3]], velocities: &[[f32; 3]], steps: u64) -> u64 {
    let mut hash = FNV_OFFSET;
    for vector in positions.iter().chain(velocities) {
        for component in vector {
            hash = fnv1a(hash, &component.to_le_bytes());
        }
    }
    fnv1a(hash, &steps.to_le_bytes())
}

fn check_vectors(field: &'static str, expected: usize, values: &[Vec3]) -> Result<(), LearnedSolverError> {
    if values.len() != expected {
        return Err(LearnedEnergyError::StateLengthMismatch {
            field,
            expected,
            actual: values.len(),
        }
        .into());
    }
    if values.iter().any(|v| !v.is_finite()) {
        return Err(LearnedSolverError::Invalid(format!(
            "{field} holds a NaN or infinite value"
        )));
    }
    Ok(())
}

/// Velocity change of `impulse` (N·s) on vertex `vertex` of `mesh`; zero for a pinned vertex.
fn impulse_kick(mesh: &LearnedEnergyMesh, vertex: usize, impulse: Vec3) -> Result<Vec3, LearnedSolverError> {
    let Some(record) = mesh.vertices.get(vertex) else {
        return Err(LearnedSolverError::Invalid(format!(
            "vertex {vertex} is outside 0..{}",
            mesh.vertices.len()
        )));
    };
    if record.pin {
        return Ok(Vec3::ZERO);
    }
    Ok(impulse / record.mass.max(MIN_VERTEX_MASS))
}

/// Slack and damping of the soft attachment of one vertex. Its stiffness is the `attach` weight of
/// the mesh times [`super::LearnedEnergyParams::attach_stiffness`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LearnedAttachment {
    /// Distance in meters from the target within which the attachment does not pull.
    pub slack: f32,
    /// Damping in seconds: the force per relative velocity divided by the stiffness.
    pub damping: f32,
}

impl LearnedAttachment {
    fn validate(self, index: usize) -> Result<(), LearnedSolverError> {
        let ok = |v: f32| v.is_finite() && v >= 0.0;
        if ok(self.slack) && ok(self.damping) {
            Ok(())
        } else {
            Err(LearnedSolverError::Invalid(format!(
                "attachment {index} needs a finite, non-negative slack and damping"
            )))
        }
    }

    /// Damping over the substep size: the weight of the damper beside a spring of weight 1.
    fn ratio(self, dt: f32) -> f32 {
        self.damping / dt
    }
}

/// Offset from the pose target to the point the attachment spring pulls to in one substep.
///
/// A spring of stiffness `k` to `t` beside a damper `c` relative to the moving target has the
/// implicit energy `k/2 |x - t|^2 + c/(2 dt) |x - (x_start + t - t_prev)|^2`. That is one spring of
/// stiffness `k (1 + r)`, `r = c / (k dt)`, to the weighted mean of both points. Slack moves the
/// spring's end to the point of the slack ball nearest to the inertial prediction, so a vertex
/// inside the ball feels no pull.
fn attachment_offset(
    x_start: DVec3,
    x_inertial: DVec3,
    target: DVec3,
    target_prev: DVec3,
    slack: f64,
    ratio: f64,
) -> DVec3 {
    let mut spring = DVec3::ZERO;
    if slack > 0.0 {
        let away = x_inertial - target;
        let distance = away.length();
        spring = if distance <= slack {
            away
        } else {
            away * (slack / distance)
        };
    }
    if ratio > 0.0 {
        let carried = x_start - target_prev;
        spring = (spring + ratio * carried) / (1.0 + ratio);
    }
    spring
}

/// The attach weights of `base` with the implicit damper folded in.
fn damped_attach(base: &[f32], attachments: &[LearnedAttachment], dt: f32) -> Vec<f32> {
    base.iter()
        .zip(attachments)
        .map(|(attach, a)| attach * (1.0 + a.ratio(dt)))
        .collect()
}

fn check_attachments(count: usize, attachments: &[LearnedAttachment]) -> Result<(), LearnedSolverError> {
    if attachments.len() != count {
        return Err(LearnedEnergyError::StateLengthMismatch {
            field: "attachments",
            expected: count,
            actual: attachments.len(),
        }
        .into());
    }
    for (index, attachment) in attachments.iter().enumerate() {
        attachment.validate(index)?;
    }
    Ok(())
}

/// CPU `f64` reference of the solver loop for one garment.
///
/// It follows the GPU stages step for step (same checks, same order, same guard), in double
/// precision and without the integer reductions, so its numbers are close to the GPU's but not
/// bit-equal.
#[derive(Debug, Clone)]
pub struct CpuLearnedSolver {
    mesh: LearnedEnergyMesh,
    graph: NetGraph,
    weights: ClothNetWeights,
    params: LearnedSolverParams,
    guard_tris: Vec<GpuGuardTriangle>,
    constraints: Vec<LearnedVertexConstraint>,
    base_attach: Vec<f32>,
    attachments: Vec<LearnedAttachment>,
    targets_prev: Option<Vec<Vec3>>,
    pinned: Vec<bool>,
    positions: Vec<DVec3>,
    velocities: Vec<DVec3>,
    counters: FaultCounters,
    stats: LearnedSolverStats,
}

impl CpuLearnedSolver {
    /// Creates the solver of one garment at rest at `positions`.
    ///
    /// # Errors
    /// Returns [`LearnedSolverError`] when the mesh, the parameters or the position slice is
    /// invalid.
    pub fn new(
        mesh: &LearnedEnergyMesh,
        weights: &ClothNetWeights,
        params: LearnedSolverParams,
        positions: &[Vec3],
    ) -> Result<Self, LearnedSolverError> {
        params.validate()?;
        let graph = NetGraph::from_mesh(mesh)?;
        let _ = params.energy.to_gpu(mesh)?;
        let n = mesh.vertices.len();
        check_vectors("positions", n, positions)?;
        Ok(Self {
            mesh: mesh.clone(),
            graph,
            weights: weights.clone(),
            params,
            guard_tris: guard_triangles(mesh),
            constraints: vec![LearnedVertexConstraint::default(); n],
            base_attach: mesh.vertices.iter().map(|v| v.attach).collect(),
            attachments: vec![LearnedAttachment::default(); n],
            targets_prev: None,
            pinned: mesh.vertices.iter().map(|v| v.pin).collect(),
            positions: positions.iter().map(|p| p.as_dvec3()).collect(),
            velocities: vec![DVec3::ZERO; n],
            counters: FaultCounters::default(),
            stats: LearnedSolverStats::default(),
        })
    }

    /// Replaces the pose constraints of every vertex.
    ///
    /// # Errors
    /// Returns [`LearnedSolverError`] when the slice length differs from the vertex count or a
    /// constraint is out of range.
    pub fn set_constraints(
        &mut self,
        constraints: &[LearnedVertexConstraint],
    ) -> Result<(), LearnedSolverError> {
        if constraints.len() != self.positions.len() {
            return Err(LearnedEnergyError::StateLengthMismatch {
                field: "constraints",
                expected: self.positions.len(),
                actual: constraints.len(),
            }
            .into());
        }
        for (index, constraint) in constraints.iter().enumerate() {
            constraint.validate(index)?;
        }
        self.constraints = constraints.to_vec();
        Ok(())
    }

    /// Replaces the slack and damping of the soft attachment of every vertex.
    ///
    /// # Errors
    /// Returns [`LearnedSolverError`] when the slice length differs from the vertex count or a value
    /// is negative or not finite.
    pub fn set_attachments(&mut self, attachments: &[LearnedAttachment]) -> Result<(), LearnedSolverError> {
        check_attachments(self.positions.len(), attachments)?;
        let weights = damped_attach(&self.base_attach, attachments, self.params.energy.dt);
        for (vertex, attach) in self.mesh.vertices.iter_mut().zip(weights) {
            vertex.attach = attach;
        }
        self.attachments = attachments.to_vec();
        Ok(())
    }

    /// Changes the iterations per substep and the velocity damping (1/s) from the next substep on.
    ///
    /// # Errors
    /// Returns [`LearnedSolverError::Invalid`] for a value out of range.
    pub fn set_effort(&mut self, iterations: u32, damping: f32) -> Result<(), LearnedSolverError> {
        let params = LearnedSolverParams {
            iterations,
            damping,
            ..self.params
        };
        params.validate()?;
        self.params = params;
        Ok(())
    }

    /// Overwrites the whole state. The attachments' dampers take the next targets as still.
    ///
    /// # Errors
    /// Returns [`LearnedSolverError`] for a wrong length or a non-finite value.
    pub fn set_state(&mut self, positions: &[Vec3], velocities: &[Vec3]) -> Result<(), LearnedSolverError> {
        let n = self.positions.len();
        check_vectors("positions", n, positions)?;
        check_vectors("velocities", n, velocities)?;
        self.positions = positions.iter().map(|p| p.as_dvec3()).collect();
        self.velocities = velocities.iter().map(|v| v.as_dvec3()).collect();
        self.targets_prev = None;
        Ok(())
    }

    /// Current vertex positions.
    #[must_use]
    pub fn positions(&self) -> &[DVec3] {
        &self.positions
    }

    /// Current vertex velocities.
    #[must_use]
    pub fn velocities(&self) -> &[DVec3] {
        &self.velocities
    }

    /// Overwrites the position of one vertex without any check; the guard of the next substep
    /// sees the value as it is. Returns false when `vertex` is out of range.
    pub fn set_position(&mut self, vertex: usize, position: DVec3) -> bool {
        match self.positions.get_mut(vertex) {
            Some(slot) => {
                *slot = position;
                true
            }
            None => false,
        }
    }

    /// Adds `impulse` (N·s) to one vertex: its velocity changes by `impulse / mass` before the
    /// next substep. A pinned vertex ignores it.
    ///
    /// # Errors
    /// Returns [`LearnedSolverError::Invalid`] when `vertex` is out of range.
    pub fn apply_impulse(&mut self, vertex: usize, impulse: Vec3) -> Result<(), LearnedSolverError> {
        let kick = impulse_kick(&self.mesh, vertex, impulse)?;
        self.velocities[vertex] += kick.as_dvec3();
        Ok(())
    }

    /// Counters and results of the last substep.
    #[must_use]
    pub fn stats(&self) -> LearnedSolverStats {
        self.stats
    }

    /// [`replay_digest`] of the current state, with positions and velocities rounded to `f32`.
    #[must_use]
    pub fn replay_digest(&self) -> u64 {
        let narrow =
            |values: &[DVec3]| -> Vec<[f32; 3]> { values.iter().map(|v| v.as_vec3().to_array()).collect() };
        replay_digest(
            &narrow(&self.positions),
            &narrow(&self.velocities),
            self.stats.steps,
        )
    }

    /// Runs one substep toward `targets` (pose target per vertex) under `f_wind` (nodal wind
    /// force per vertex). Returns the fault when the guard reset the garment to `targets`.
    ///
    /// # Errors
    /// Returns [`LearnedSolverError`] when a slice has the wrong length or holds a non-finite
    /// value. A fault inside the solve is not an error: it is the returned value.
    pub fn step(
        &mut self,
        targets: &[Vec3],
        f_wind: &[Vec3],
    ) -> Result<Option<SolverFault>, LearnedSolverError> {
        let _span = tracing::debug_span!(target: "regia_physics", "cloth_learned_solver_step_cpu").entered();
        let n = self.positions.len();
        check_vectors("targets", n, targets)?;
        check_vectors("f_wind", n, f_wind)?;
        let targets_prev = self.targets_prev.replace(targets.to_vec());
        let targets: Vec<DVec3> = targets.iter().map(|t| t.as_dvec3()).collect();
        let f_wind: Vec<DVec3> = f_wind.iter().map(|f| f.as_dvec3()).collect();

        let dt = f64::from(self.params.energy.dt);
        let max_displacement = f64::from(MAX_SUBSTEP_DISPLACEMENT);
        let fault_mask = FLAG_NON_FINITE | FLAG_EXPLOSION;
        let mut sticky = 0_u32;

        // Substep start: check the incoming state, predict, snap pins, anchor.
        if !all_finite(&self.positions) || !all_finite(&self.velocities) {
            sticky |= FLAG_NON_FINITE;
        }
        for (v, pin) in self.velocities.iter().zip(&self.pinned) {
            if !*pin && dt * v.length() > max_displacement {
                sticky |= FLAG_EXPLOSION;
            }
        }
        let x_start = self.positions.clone();
        let x_inertial: Vec<DVec3> = self
            .positions
            .iter()
            .zip(&self.velocities)
            .map(|(x, v)| *x + dt * *v)
            .collect();
        let pull_to: Vec<DVec3> = (0..n)
            .map(|i| {
                let a = self.attachments[i];
                let prev = targets_prev.as_ref().map_or(targets[i], |t| t[i].as_dvec3());
                targets[i]
                    + attachment_offset(
                        self.positions[i],
                        x_inertial[i],
                        targets[i],
                        prev,
                        f64::from(a.slack),
                        f64::from(a.ratio(self.params.energy.dt)),
                    )
            })
            .collect();
        let mut x = self.positions.clone();
        for ((slot, target), pin) in x.iter_mut().zip(&targets).zip(&self.pinned) {
            if *pin {
                *slot = *target;
            }
        }
        let mut x_ref = x.clone();
        let mut prev_grad = vec![DVec3::ZERO; n];
        let mut prev_update = vec![DVec3::ZERO; n];
        let floor = f64::from(MIN_LOG_SCALE);
        let cap = f64::from(self.params.log_scale_cap());
        let mut prev_log_scale = self
            .weights
            .meta()
            .log_scale_init
            .map(|v| f64::from(v).clamp(floor, cap));

        let radius = f64::from(self.params.truncation_radius());
        let refresh_radius = f64::from(self.params.refresh_radius());
        let total_iterations = self.params.iterations;
        let mut iterations = 0_u32;
        let mut residual = 0.0_f64;
        let mut x_next = vec![DVec3::ZERO; n];
        let mut update = vec![DVec3::ZERO; n];

        // After a fault nothing is committed for the rest of the substep, so the loop can stop.
        while iterations < total_iterations && sticky & fault_mask == 0 {
            let mut iter_flags = 0_u32;
            let evaluation = evaluate_total_energy_f64(
                &self.mesh,
                &x,
                &x_inertial,
                &pull_to,
                &f_wind,
                &self.params.energy,
                true,
            )?;
            let grad = evaluation.gradients;
            if !all_finite(&grad) {
                iter_flags |= FLAG_NON_FINITE;
            }
            let out = forward_reference(
                &self.weights,
                &self.graph,
                &NetInputs {
                    grad: &grad,
                    prev_grad: &prev_grad,
                    prev_update: &prev_update,
                    prev_log_scale,
                    pinned: &self.pinned,
                },
            )?;
            if out.non_finite {
                iter_flags |= FLAG_NON_FINITE;
            }
            residual = out.residual;
            let log_scale = [
                (prev_log_scale[0] + out.increment[0]).clamp(floor, cap),
                (prev_log_scale[1] + out.increment[1]).clamp(floor, cap),
                (prev_log_scale[2] + out.increment[2]).clamp(floor, cap),
            ];
            let scale = DVec3::new(log_scale[0].exp(), log_scale[1].exp(), log_scale[2].exp());

            for i in 0..n {
                let pose = targets[i];
                if self.pinned[i] {
                    update[i] = DVec3::ZERO;
                    x_next[i] = pose;
                } else {
                    update[i] = scale * out.direction[i];
                    let mut proposal = x[i] + update[i];
                    let constraint = self.constraints[i];
                    if let Some(reach) = constraint.reach {
                        let offset = proposal - pose;
                        let dist = offset.length();
                        if dist > f64::from(reach) {
                            proposal = pose + offset * (f64::from(reach) / dist);
                        }
                    }
                    let normal_len = f64::from(constraint.normal.length());
                    if let Some(standoff) = constraint.standoff
                        && normal_len > 0.0
                    {
                        let unit = constraint.normal.as_dvec3() / normal_len;
                        let depth = (proposal - pose).dot(unit) + f64::from(standoff);
                        if depth < 0.0 {
                            proposal -= depth * unit;
                        }
                    }
                    let mut candidate = proposal;
                    if self.params.dat {
                        // Largest fraction of the move that stays inside the ball around the reference.
                        let d0 = x[i] - x_ref[i];
                        let delta = proposal - x[i];
                        let qa = delta.dot(delta);
                        let qb = d0.dot(delta);
                        let qc = d0.dot(d0) - radius * radius;
                        let t = if qc < 0.0 {
                            ((-qb + (qb * qb - qa * qc).max(0.0).sqrt()) / qa.max(1.0e-20)).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        candidate = x[i] + t * delta;
                        if (candidate - x_ref[i]).length() >= refresh_radius {
                            iter_flags |= FLAG_REFRESH_NEEDED;
                        }
                    }
                    if (candidate - x_start[i]).length() > max_displacement {
                        iter_flags |= FLAG_EXPLOSION;
                    }
                    x_next[i] = candidate;
                }
                if !x_next[i].is_finite() || !update[i].is_finite() {
                    iter_flags |= FLAG_NON_FINITE;
                }
            }

            sticky |= iter_flags & fault_mask;
            if sticky & fault_mask == 0 {
                x.copy_from_slice(&x_next);
                prev_grad = grad;
                prev_update.copy_from_slice(&update);
                prev_log_scale = log_scale;
                if iter_flags & FLAG_REFRESH_NEEDED != 0 && iterations + 1 < total_iterations {
                    x_ref.copy_from_slice(&x);
                }
            }
            iterations += 1;
        }

        // Substep end: stretch check, then either the damped velocity or the guard reset.
        if let Some(fault) = check_edges(&x, &self.guard_tris) {
            sticky |= fault.flag();
        }
        let fault = classify_flags(sticky);
        if let Some(kind) = fault {
            self.positions.copy_from_slice(&targets);
            self.velocities.fill(DVec3::ZERO);
            self.counters.record(kind);
        } else {
            let damping = (-f64::from(self.params.damping) * dt).exp();
            let rest_sq = f64::from(VELOCITY_REST_EPS) * f64::from(VELOCITY_REST_EPS);
            for i in 0..n {
                let mut v = DVec3::ZERO;
                if !self.pinned[i] {
                    v = ((x[i] - x_start[i]) / dt) * damping;
                    if v.length_squared() < rest_sq {
                        v = DVec3::ZERO;
                    }
                }
                self.velocities[i] = v;
            }
            self.positions = x;
        }
        self.stats = LearnedSolverStats {
            steps: self.stats.steps + 1,
            iterations,
            residual: residual as f32,
            nan_faults: self.counters.nan_faults,
            explosion_faults: self.counters.explosion_faults,
            last_flags: sticky,
            last_fault: fault,
            log_scale: prev_log_scale.map(|v| v as f32),
        };
        Ok(fault)
    }
}

/// The wgpu compute solver loop.
#[cfg(feature = "cloth-gpu")]
pub mod gpu {
    use glam::Vec3;
    use tracing::debug_span;
    use wgpu::util::DeviceExt;

    use super::super::gpu_energy::GpuEnergyEvaluator;
    use super::super::guard::{GpuGuardTriangle, MAX_EDGE_STRETCH_RATIO, classify_flags, guard_triangles};
    use super::super::net::gpu::{
        GpuNet, bind_buffers, build_pipelines, encode_pass, layout_entries, shader_source, submit_and_read,
        words_f32, words_u32, workgroups_1d, zeroed_storage,
    };
    use super::super::net::{
        GpuNetParams, NET_STATE_WORDS, NS_EXPLOSION_FAULTS, NS_ITERATION, NS_LAST_FLAGS, NS_NAN_FAULTS,
        NS_PREV_LOG_SCALE, NS_RESIDUAL_BITS, NetGraph,
    };
    use super::super::weights::ClothNetWeights;
    use super::super::{GpuVertexKinematics, LearnedEnergyError, LearnedEnergyMesh, MIN_LOG_SCALE};
    use super::{
        GpuNetAnchors, GpuNetConstraint, GpuNetStepOut, LearnedAttachment, LearnedSolverError,
        LearnedSolverParams, LearnedSolverStats, LearnedVertexConstraint, MAX_SUBSTEP_DISPLACEMENT,
        check_attachments, check_vectors, damped_attach, impulse_kick, replay_digest,
    };

    /// State of one garment read back from the GPU.
    #[derive(Debug, Clone, PartialEq)]
    pub struct GpuSolverSnapshot {
        /// Vertex positions.
        pub positions: Vec<[f32; 3]>,
        /// Vertex velocities.
        pub velocities: Vec<[f32; 3]>,
        /// Counters and results of the last substep.
        pub stats: LearnedSolverStats,
    }

    impl GpuSolverSnapshot {
        /// [`replay_digest`] of this state.
        #[must_use]
        pub fn replay_digest(&self) -> u64 {
            replay_digest(&self.positions, &self.velocities, self.stats.steps)
        }
    }

    /// Bytes of the two resolved timestamps.
    const TIMER_BYTES: u64 = 16;

    /// Timestamps around the last substep.
    #[derive(Debug)]
    struct Timer {
        queries: wgpu::QuerySet,
        resolved: wgpu::Buffer,
        period_ns: f32,
    }

    impl Timer {
        /// `None` on a device that cannot write timestamps between passes.
        fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Option<Self> {
            if !device
                .features()
                .contains(wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS)
            {
                return None;
            }
            Some(Self {
                queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("cloth_learned_timer"),
                    ty: wgpu::QueryType::Timestamp,
                    count: 2,
                }),
                resolved: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("cloth_learned_timer"),
                    size: TIMER_BYTES,
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }),
                period_ns: queue.get_timestamp_period(),
            })
        }
    }

    /// A state copy the GPU has not finished yet.
    #[derive(Debug)]
    struct InFlight {
        staging: wgpu::Buffer,
        // A receiver is not `Sync`; the solver has to be to live in a component.
        ready: std::sync::Mutex<std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>>,
        steps: u64,
    }

    /// The solver of one garment on the GPU. Every buffer, flag word and counter belongs to this
    /// garment alone, so a fault here cannot reach another garment.
    #[derive(Debug)]
    pub struct GpuLearnedSolver {
        energy: GpuEnergyEvaluator,
        net: GpuNet,
        mesh: LearnedEnergyMesh,
        params: LearnedSolverParams,
        velocities: wgpu::Buffer,
        constraints: wgpu::Buffer,
        kicks: wgpu::Buffer,
        pending_kicks: Vec<[f32; 4]>,
        kicks_pending: bool,
        kicks_on_gpu: bool,
        base_attach: Vec<f32>,
        attachments: Vec<LearnedAttachment>,
        targets_prev: Option<Vec<Vec3>>,
        log_scale_init: [f32; 3],
        rms_eps: f32,
        layernorm_eps: f32,
        timer: Option<Timer>,
        in_flight: Option<InFlight>,
        guard_triangle_count: u32,
        begin_pipelines: Vec<wgpu::ComputePipeline>,
        begin_bind: wgpu::BindGroup,
        step_pipelines: Vec<wgpu::ComputePipeline>,
        step_bind: wgpu::BindGroup,
        accept_pipelines: Vec<wgpu::ComputePipeline>,
        accept_bind: wgpu::BindGroup,
        finish_pipelines: Vec<wgpu::ComputePipeline>,
        finish_bind: wgpu::BindGroup,
        steps: u64,
    }

    impl GpuLearnedSolver {
        /// Creates the solver of one garment at rest at `positions`: uploads the mesh, the
        /// network and the solver parameters and compiles every stage.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError`] when the mesh, the parameters or the position slice is
        /// invalid, or the device lacks the compute limits of spec 55 § 11.9.
        pub fn new(
            device: &wgpu::Device,
            queue: &wgpu::Queue,
            mesh: &LearnedEnergyMesh,
            weights: &ClothNetWeights,
            params: LearnedSolverParams,
            positions: &[Vec3],
        ) -> Result<Self, LearnedSolverError> {
            let _span = debug_span!(target: "regia_physics", "cloth_learned_solver_new").entered();
            params.validate()?;
            let graph = NetGraph::from_mesh(mesh)?;
            let energy_params = params.energy.to_gpu(mesh)?;
            let n = mesh.vertices.len();
            check_vectors("positions", n, positions)?;

            let energy = GpuEnergyEvaluator::new(device, mesh)?;
            let energy_buffers = energy.buffers();
            queue.write_buffer(&energy_buffers.params, 0, bytemuck::bytes_of(&energy_params));
            let gpu_positions: Vec<[f32; 4]> = positions.iter().map(|p| [p.x, p.y, p.z, 0.0]).collect();
            queue.write_buffer(&energy_buffers.positions, 0, bytemuck::cast_slice(&gpu_positions));

            let net = GpuNet::new(
                device,
                weights,
                &graph,
                &energy_buffers.grad_out,
                &energy_buffers.vertex_static,
            )?;
            let guard_rows = guard_triangles(mesh);
            let guard_triangle_count = guard_rows.len() as u32;
            let meta = weights.meta();
            let (log_scale_init, rms_eps, layernorm_eps) =
                (meta.log_scale_init, meta.rms_eps, meta.layernorm_eps);

            let n_bytes = n as u64;
            let velocities = zeroed_storage(device, "cloth_learned_velocities", n_bytes * 16);
            let kicks = zeroed_storage(device, "cloth_learned_kicks", n_bytes * 16);
            let anchors = zeroed_storage(
                device,
                "cloth_learned_anchors",
                n_bytes * std::mem::size_of::<GpuNetAnchors>() as u64,
            );
            let step_out = zeroed_storage(
                device,
                "cloth_learned_step_out",
                n_bytes * std::mem::size_of::<GpuNetStepOut>() as u64,
            );
            let open_constraints = vec![LearnedVertexConstraint::default().to_gpu(); n];
            let constraints = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("cloth_learned_constraints"),
                contents: bytemuck::cast_slice(&open_constraints),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            });
            // A storage binding cannot be empty: a garment without triangles binds one unused row.
            let guard_contents = if guard_rows.is_empty() {
                vec![GpuGuardTriangle::default()]
            } else {
                guard_rows
            };
            let guard_tris = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("cloth_learned_guard_tris"),
                contents: bytemuck::cast_slice(&guard_contents),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            });

            let net_buffers = net.buffers();
            let (begin_layout, begin_pipelines) = build_pipelines(
                device,
                "cloth_learned_net_begin",
                shader_source("net-begin.wgsl"),
                &layout_entries(&[false, true, true, false, false, false, false, true]),
                &["begin_global", "begin_vertices"],
            );
            let begin_bind = bind_buffers(
                device,
                "cloth_learned_net_begin",
                &begin_layout,
                &[
                    &net_buffers.params,
                    &energy_buffers.positions,
                    &velocities,
                    &energy_buffers.vertex_static,
                    &energy_buffers.vertex_kinematics,
                    &anchors,
                    &net_buffers.history,
                    &net_buffers.net_state,
                    &kicks,
                ],
            );
            let (step_layout, step_pipelines) = build_pipelines(
                device,
                "cloth_learned_net_step",
                shader_source("net-step.wgsl"),
                &layout_entries(&[true, true, true, true, true, true, false, false]),
                &["solver_step"],
            );
            let step_bind = bind_buffers(
                device,
                "cloth_learned_net_step",
                &step_layout,
                &[
                    &net_buffers.params,
                    &energy_buffers.positions,
                    &net_buffers.direction,
                    &energy_buffers.vertex_static,
                    &energy_buffers.vertex_kinematics,
                    &anchors,
                    &constraints,
                    &net_buffers.net_state,
                    &step_out,
                ],
            );
            let (accept_layout, accept_pipelines) = build_pipelines(
                device,
                "cloth_learned_net_accept",
                shader_source("net-accept.wgsl"),
                &layout_entries(&[false, true, true, false, false, false, false]),
                &["accept_merge", "accept_vertices", "accept_finish"],
            );
            let accept_bind = bind_buffers(
                device,
                "cloth_learned_net_accept",
                &accept_layout,
                &[
                    &net_buffers.params,
                    &energy_buffers.positions,
                    &step_out,
                    &energy_buffers.grad_out,
                    &net_buffers.history,
                    &anchors,
                    &net_buffers.net_state,
                    &energy_buffers.status,
                ],
            );
            let (finish_layout, finish_pipelines) = build_pipelines(
                device,
                "cloth_learned_net_finish",
                shader_source("net-finish.wgsl"),
                &layout_entries(&[false, false, true, true, true, true, false]),
                &["guard_edges", "finish_vertices", "finish_global"],
            );
            let finish_bind = bind_buffers(
                device,
                "cloth_learned_net_finish",
                &finish_layout,
                &[
                    &net_buffers.params,
                    &energy_buffers.positions,
                    &velocities,
                    &anchors,
                    &energy_buffers.vertex_kinematics,
                    &energy_buffers.vertex_static,
                    &guard_tris,
                    &net_buffers.net_state,
                ],
            );

            let solver = Self {
                energy,
                net,
                mesh: mesh.clone(),
                params,
                velocities,
                constraints,
                kicks,
                pending_kicks: vec![[0.0; 4]; n],
                kicks_pending: false,
                kicks_on_gpu: false,
                base_attach: mesh.vertices.iter().map(|v| v.attach).collect(),
                attachments: vec![LearnedAttachment::default(); n],
                targets_prev: None,
                log_scale_init,
                rms_eps,
                layernorm_eps,
                timer: Timer::new(device, queue),
                in_flight: None,
                guard_triangle_count,
                begin_pipelines,
                begin_bind,
                step_pipelines,
                step_bind,
                accept_pipelines,
                accept_bind,
                finish_pipelines,
                finish_bind,
                steps: 0,
            };
            solver.upload_params(queue);
            Ok(solver)
        }

        fn upload_params(&self, queue: &wgpu::Queue) {
            let params = &self.params;
            let free_count = self.mesh.vertices.iter().filter(|v| !v.pin).count() as u32;
            let dt = params.energy.dt;
            self.net.write_params(
                queue,
                &GpuNetParams {
                    counts: [
                        self.mesh.vertices.len() as u32,
                        free_count,
                        self.guard_triangle_count,
                        params.iterations,
                    ],
                    scalars0: [dt, (-params.damping * dt).exp(), self.rms_eps, self.layernorm_eps],
                    scalars1: [
                        MIN_LOG_SCALE,
                        params.log_scale_cap(),
                        params.truncation_radius(),
                        params.refresh_radius(),
                    ],
                    scalars2: [
                        MAX_SUBSTEP_DISPLACEMENT,
                        MAX_EDGE_STRETCH_RATIO,
                        if params.dat { 1.0 } else { 0.0 },
                        0.0,
                    ],
                    log_scale_init: [
                        self.log_scale_init[0],
                        self.log_scale_init[1],
                        self.log_scale_init[2],
                        0.0,
                    ],
                },
            );
        }

        /// Replaces the slack and damping of the soft attachment of every vertex.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError`] when the slice length differs from the vertex count or a
        /// value is negative or not finite.
        pub fn set_attachments(
            &mut self,
            queue: &wgpu::Queue,
            attachments: &[LearnedAttachment],
        ) -> Result<(), LearnedSolverError> {
            check_attachments(self.mesh.vertices.len(), attachments)?;
            let weights = damped_attach(&self.base_attach, attachments, self.params.energy.dt);
            for (vertex, attach) in self.mesh.vertices.iter_mut().zip(weights) {
                vertex.attach = attach;
            }
            queue.write_buffer(
                &self.energy.buffers().vertex_static,
                0,
                bytemuck::cast_slice(&self.mesh.gpu_vertices()),
            );
            self.attachments = attachments.to_vec();
            Ok(())
        }

        /// Changes the iterations per substep and the velocity damping (1/s) from the next substep on.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError::Invalid`] for a value out of range.
        pub fn set_effort(
            &mut self,
            queue: &wgpu::Queue,
            iterations: u32,
            damping: f32,
        ) -> Result<(), LearnedSolverError> {
            let params = LearnedSolverParams {
                iterations,
                damping,
                ..self.params
            };
            params.validate()?;
            if params != self.params {
                self.params = params;
                self.upload_params(queue);
            }
            Ok(())
        }

        /// Overwrites the whole state and drops queued impulses. The attachments' dampers take the
        /// next targets as still. A read-back still in flight is dropped.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError`] for a wrong length or a non-finite value.
        pub fn set_state(
            &mut self,
            queue: &wgpu::Queue,
            positions: &[Vec3],
            velocities: &[Vec3],
        ) -> Result<(), LearnedSolverError> {
            let n = self.mesh.vertices.len();
            check_vectors("positions", n, positions)?;
            check_vectors("velocities", n, velocities)?;
            let rows =
                |values: &[Vec3]| -> Vec<[f32; 4]> { values.iter().map(|v| [v.x, v.y, v.z, 0.0]).collect() };
            queue.write_buffer(
                &self.energy.buffers().positions,
                0,
                bytemuck::cast_slice(&rows(positions)),
            );
            queue.write_buffer(&self.velocities, 0, bytemuck::cast_slice(&rows(velocities)));
            self.pending_kicks.fill([0.0; 4]);
            self.kicks_pending = false;
            self.targets_prev = None;
            self.in_flight = None;
            Ok(())
        }

        /// The energy evaluator of this garment.
        #[must_use]
        pub fn energy(&self) -> &GpuEnergyEvaluator {
            &self.energy
        }

        /// The network of this garment.
        #[must_use]
        pub fn net(&self) -> &GpuNet {
            &self.net
        }

        /// Parameters this solver was created with.
        #[must_use]
        pub fn params(&self) -> &LearnedSolverParams {
            &self.params
        }

        /// Substeps submitted since the solver was created.
        #[must_use]
        pub fn steps(&self) -> u64 {
            self.steps
        }

        /// Replaces the pose constraints of every vertex.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError`] when the slice length differs from the vertex count or a
        /// constraint is out of range.
        pub fn set_constraints(
            &self,
            queue: &wgpu::Queue,
            constraints: &[LearnedVertexConstraint],
        ) -> Result<(), LearnedSolverError> {
            let n = self.mesh.vertices.len();
            if constraints.len() != n {
                return Err(LearnedEnergyError::StateLengthMismatch {
                    field: "constraints",
                    expected: n,
                    actual: constraints.len(),
                }
                .into());
            }
            let mut rows: Vec<GpuNetConstraint> = Vec::with_capacity(n);
            for (index, constraint) in constraints.iter().enumerate() {
                constraint.validate(index)?;
                rows.push(constraint.to_gpu());
            }
            queue.write_buffer(&self.constraints, 0, bytemuck::cast_slice(&rows));
            Ok(())
        }

        /// Overwrites the position of one vertex without any check; the guard of the next substep
        /// sees the value as it is.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError::Invalid`] when `vertex` is out of range.
        pub fn set_position(
            &self,
            queue: &wgpu::Queue,
            vertex: usize,
            position: [f32; 3],
        ) -> Result<(), LearnedSolverError> {
            if vertex >= self.mesh.vertices.len() {
                return Err(LearnedSolverError::Invalid(format!(
                    "vertex {vertex} is outside 0..{}",
                    self.mesh.vertices.len()
                )));
            }
            let row = [position[0], position[1], position[2], 0.0];
            queue.write_buffer(
                &self.energy.buffers().positions,
                vertex as u64 * 16,
                bytemuck::cast_slice(&row),
            );
            Ok(())
        }

        /// Queues `impulse` (N·s) on one vertex: its velocity changes by `impulse / mass` at the
        /// start of the next substep. A pinned vertex ignores it.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError::Invalid`] when `vertex` is out of range.
        pub fn apply_impulse(&mut self, vertex: usize, impulse: Vec3) -> Result<(), LearnedSolverError> {
            let kick = impulse_kick(&self.mesh, vertex, impulse)?;
            let slot = &mut self.pending_kicks[vertex];
            slot[0] += kick.x;
            slot[1] += kick.y;
            slot[2] += kick.z;
            self.kicks_pending = true;
            Ok(())
        }

        /// Encodes one whole substep. Each dispatch is its own compute pass, so every stage sees
        /// the finished output of the one before it.
        fn encode_substep(&self, encoder: &mut wgpu::CommandEncoder) -> Result<(), LearnedEnergyError> {
            let groups = workgroups_1d(self.mesh.vertices.len() as u32)?;
            encode_pass(
                encoder,
                "begin_global",
                &self.begin_pipelines[0],
                &self.begin_bind,
                1,
            );
            encode_pass(
                encoder,
                "begin_vertices",
                &self.begin_pipelines[1],
                &self.begin_bind,
                groups,
            );
            for _ in 0..self.params.iterations {
                self.energy.encode_all(encoder)?;
                self.net.encode_forward(encoder)?;
                encode_pass(
                    encoder,
                    "solver_step",
                    &self.step_pipelines[0],
                    &self.step_bind,
                    groups,
                );
                encode_pass(
                    encoder,
                    "accept_merge",
                    &self.accept_pipelines[0],
                    &self.accept_bind,
                    1,
                );
                encode_pass(
                    encoder,
                    "accept_vertices",
                    &self.accept_pipelines[1],
                    &self.accept_bind,
                    groups,
                );
                encode_pass(
                    encoder,
                    "accept_finish",
                    &self.accept_pipelines[2],
                    &self.accept_bind,
                    1,
                );
            }
            if self.guard_triangle_count > 0 {
                let tri_groups = workgroups_1d(self.guard_triangle_count)?;
                encode_pass(
                    encoder,
                    "guard_edges",
                    &self.finish_pipelines[0],
                    &self.finish_bind,
                    tri_groups,
                );
            }
            encode_pass(
                encoder,
                "finish_vertices",
                &self.finish_pipelines[1],
                &self.finish_bind,
                groups,
            );
            encode_pass(
                encoder,
                "finish_global",
                &self.finish_pipelines[2],
                &self.finish_bind,
                1,
            );
            Ok(())
        }

        /// Runs one substep toward `targets` (pose target per vertex) under `f_wind` (nodal wind
        /// force per vertex): one submission, no readback. A fault inside the solve resets this
        /// garment to `targets` in the same submission and shows up in [`Self::read_snapshot`].
        ///
        /// # Errors
        /// Returns [`LearnedSolverError`] when a slice has the wrong length or holds a non-finite
        /// value, or the dispatch is too large.
        pub fn step(
            &mut self,
            device: &wgpu::Device,
            queue: &wgpu::Queue,
            targets: &[Vec3],
            f_wind: &[Vec3],
        ) -> Result<(), LearnedSolverError> {
            let _span = debug_span!(target: "regia_physics", "cloth_learned_solver_step_gpu").entered();
            let n = self.mesh.vertices.len();
            check_vectors("targets", n, targets)?;
            check_vectors("f_wind", n, f_wind)?;
            // The substep-start stage replaces the inertial lane, which carries the previous target
            // and the slack in, and turns the spare lanes into the attachment offset.
            let dt = self.params.energy.dt;
            let previous = self.targets_prev.replace(targets.to_vec());
            let previous = previous.as_deref().unwrap_or(targets);
            let kinematics: Vec<GpuVertexKinematics> = (0..n)
                .map(|i| {
                    let (target, prev, wind, attachment) =
                        (targets[i], previous[i], f_wind[i], self.attachments[i]);
                    GpuVertexKinematics {
                        x_inertial: [prev.x, prev.y, prev.z, attachment.slack],
                        pose_target: [target.x, target.y, target.z, attachment.ratio(dt)],
                        f_wind: [wind.x, wind.y, wind.z, 0.0],
                    }
                })
                .collect();
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("cloth_learned_solver_encoder"),
            });
            if let Some(timer) = &self.timer {
                encoder.write_timestamp(&timer.queries, 0);
            }
            self.encode_substep(&mut encoder)?;
            if let Some(timer) = &self.timer {
                encoder.write_timestamp(&timer.queries, 1);
                encoder.resolve_query_set(&timer.queries, 0..2, &timer.resolved, 0);
            }

            queue.write_buffer(
                &self.energy.buffers().vertex_kinematics,
                0,
                bytemuck::cast_slice(&kinematics),
            );
            if self.kicks_pending {
                queue.write_buffer(&self.kicks, 0, bytemuck::cast_slice(&self.pending_kicks));
                self.pending_kicks.fill([0.0; 4]);
                self.kicks_pending = false;
                self.kicks_on_gpu = true;
            } else if self.kicks_on_gpu {
                queue.write_buffer(&self.kicks, 0, bytemuck::cast_slice(&self.pending_kicks));
                self.kicks_on_gpu = false;
            }
            queue.submit([encoder.finish()]);
            self.steps += 1;
            Ok(())
        }

        /// Reads positions, velocities and counters back. This waits for the GPU; the solver
        /// itself never needs it.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError`] when the readback fails.
        pub fn read_snapshot(
            &self,
            device: &wgpu::Device,
            queue: &wgpu::Queue,
        ) -> Result<GpuSolverSnapshot, LearnedSolverError> {
            let _span = debug_span!(target: "regia_physics", "cloth_learned_solver_read_snapshot").entered();
            let vector_bytes = self.mesh.vertices.len() as u64 * 16;
            let state_bytes = NET_STATE_WORDS as u64 * 4;
            let encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("cloth_learned_solver_readback"),
            });
            let bytes = submit_and_read(
                device,
                queue,
                encoder,
                &[
                    (&self.energy.buffers().positions, vector_bytes),
                    (&self.velocities, vector_bytes),
                    (&self.net.buffers().net_state, state_bytes),
                ],
            )?;
            Ok(Self::decode(&bytes, vector_bytes as usize, self.steps))
        }

        /// Starts copying the current state to the CPU without waiting. Does nothing while an
        /// earlier request is in flight, so at most one copy exists.
        pub fn request_snapshot(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
            if self.in_flight.is_some() {
                return;
            }
            let vector_bytes = self.mesh.vertices.len() as u64 * 16;
            let state_bytes = NET_STATE_WORDS as u64 * 4;
            let staging = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("cloth_learned_solver_async_readback"),
                size: 2 * vector_bytes + state_bytes + TIMER_BYTES,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("cloth_learned_solver_async_readback"),
            });
            let mut offset = 0;
            for (buffer, bytes) in [
                (&self.energy.buffers().positions, vector_bytes),
                (&self.velocities, vector_bytes),
                (&self.net.buffers().net_state, state_bytes),
            ] {
                encoder.copy_buffer_to_buffer(buffer, 0, &staging, offset, bytes);
                offset += bytes;
            }
            if let Some(timer) = &self.timer {
                encoder.copy_buffer_to_buffer(&timer.resolved, 0, &staging, offset, TIMER_BYTES);
            }
            queue.submit([encoder.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            staging.slice(..).map_async(wgpu::MapMode::Read, move |result| {
                // The receiver is gone when the request was dropped.
                let _ = tx.send(result);
            });
            self.in_flight = Some(InFlight {
                staging,
                ready: std::sync::Mutex::new(rx),
                steps: self.steps,
            });
        }

        /// The state of the last [`Self::request_snapshot`] and the GPU time of its last substep in
        /// milliseconds, once the copy arrived. `None` while it is in flight and without a request.
        /// The time is `None` on a device without timestamp queries.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError`] when the device poll or the buffer map failed.
        pub fn poll_snapshot(
            &mut self,
            device: &wgpu::Device,
        ) -> Result<Option<(GpuSolverSnapshot, Option<f32>)>, LearnedSolverError> {
            let Some(request) = &self.in_flight else {
                return Ok(None);
            };
            let fail = |e: String| LearnedSolverError::from(LearnedEnergyError::ReadBack(e));
            device
                .poll(wgpu::PollType::Poll)
                .map_err(|e| fail(e.to_string()))?;
            let outcome = match request.ready.lock() {
                Ok(ready) => ready.try_recv(),
                Err(poisoned) => poisoned.into_inner().try_recv(),
            };
            match outcome {
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(None),
                Err(e) => {
                    self.in_flight = None;
                    return Err(fail(e.to_string()));
                }
                Ok(Err(e)) => {
                    self.in_flight = None;
                    return Err(fail(e.to_string()));
                }
                Ok(Ok(())) => {}
            }
            let vector_bytes = self.mesh.vertices.len() * 16;
            let state_end = 2 * vector_bytes + NET_STATE_WORDS * 4;
            let steps = request.steps;
            let bytes = request
                .staging
                .slice(..)
                .get_mapped_range()
                .map(|view| view.to_vec())
                .map_err(|e| fail(e.to_string()))?;
            request.staging.unmap();
            self.in_flight = None;
            let time = self.timer.as_ref().map(|timer| {
                let ticks = |at: usize| {
                    let mut word = [0_u8; 8];
                    word.copy_from_slice(&bytes[state_end + at..state_end + at + 8]);
                    u64::from_le_bytes(word)
                };
                ticks(8).saturating_sub(ticks(0)) as f32 * timer.period_ns * 1e-6
            });
            Ok(Some((
                Self::decode(&bytes[..state_end], vector_bytes, steps),
                time,
            )))
        }

        fn decode(bytes: &[u8], vector_bytes: usize, steps: u64) -> GpuSolverSnapshot {
            let (position_part, rest) = bytes.split_at(vector_bytes);
            let (velocity_part, state_part) = rest.split_at(vector_bytes);
            let vectors = |part: &[u8]| -> Vec<[f32; 3]> {
                words_f32(part)
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|v| [v[0], v[1], v[2]])
                    .collect()
            };
            let state = words_u32(state_part);
            let last_flags = state[NS_LAST_FLAGS];
            GpuSolverSnapshot {
                positions: vectors(position_part),
                velocities: vectors(velocity_part),
                stats: LearnedSolverStats {
                    steps,
                    iterations: state[NS_ITERATION],
                    residual: f32::from_bits(state[NS_RESIDUAL_BITS]),
                    nan_faults: u64::from(state[NS_NAN_FAULTS]),
                    explosion_faults: u64::from(state[NS_EXPLOSION_FAULTS]),
                    last_flags,
                    last_fault: classify_flags(last_flags),
                    log_scale: [
                        f32::from_bits(state[NS_PREV_LOG_SCALE]),
                        f32::from_bits(state[NS_PREV_LOG_SCALE + 1]),
                        f32::from_bits(state[NS_PREV_LOG_SCALE + 2]),
                    ],
                },
            }
        }

        /// [`replay_digest`] of the current GPU state. This waits for the GPU.
        ///
        /// # Errors
        /// Returns [`LearnedSolverError`] when the readback fails.
        pub fn replay_digest(
            &self,
            device: &wgpu::Device,
            queue: &wgpu::Queue,
        ) -> Result<u64, LearnedSolverError> {
            Ok(self.read_snapshot(device, queue)?.replay_digest())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_parameters_match_the_spec_numbers() {
        let params = LearnedSolverParams::default();
        assert!(params.validate().is_ok());
        assert_eq!(params.iterations, 10);
        assert!((params.truncation_radius() - 0.0085).abs() < 1.0e-7);
        assert!((params.refresh_radius() - 0.0068).abs() < 1.0e-7);
        assert!((params.log_scale_cap() - (-4.767_689)).abs() < 1.0e-4);

        for broken in [
            LearnedSolverParams {
                iterations: 0,
                ..params
            },
            LearnedSolverParams {
                iterations: 31,
                ..params
            },
            LearnedSolverParams {
                damping: -1.0,
                ..params
            },
            LearnedSolverParams {
                query_radius: 0.0,
                ..params
            },
            LearnedSolverParams { gamma: 1.5, ..params },
            LearnedSolverParams {
                gamma: f32::NAN,
                ..params
            },
        ] {
            assert_eq!(
                broken.validate().map_err(|e| e.code()),
                Err("cloth_solver_invalid")
            );
        }
    }

    /// Heights of a weight of 0.1 kg on an attachment of 10 N/m whose target rose by 0.1 m, one per
    /// substep. Every substep ends in the minimum of the inertia, weight and attachment energies,
    /// which is where a converged solver ends.
    fn attached_weight(attachment: LearnedAttachment, dt: f32, gravity: f64, substeps: usize) -> Vec<f64> {
        const MASS: f64 = 0.1;
        const STIFFNESS: f64 = 10.0;
        let step = f64::from(dt);
        let target = DVec3::Y * 0.1;
        let pull = STIFFNESS * f64::from(damped_attach(&[1.0], &[attachment], dt)[0]);
        let inertia = MASS / (step * step);
        let (mut x, mut v) = (DVec3::ZERO, DVec3::ZERO);
        (0..substeps)
            .map(|_| {
                let ahead = x + step * v;
                let to = target
                    + attachment_offset(
                        x,
                        ahead,
                        target,
                        target,
                        f64::from(attachment.slack),
                        f64::from(attachment.ratio(dt)),
                    );
                let end = (inertia * ahead + pull * to - DVec3::Y * (MASS * gravity)) / (inertia + pull);
                v = (end - x) / step;
                x = end;
                x.y
            })
            .collect()
    }

    #[test]
    fn attach_damping_decays_a_swing_at_the_rate_of_its_seconds() {
        // The square root of 10 N/m over 0.1 kg.
        const OMEGA: f64 = 10.0;
        let decrement = |seconds: f64| {
            let attachment = LearnedAttachment {
                slack: 0.0,
                damping: seconds as f32,
            };
            let heights = attached_weight(attachment, 1.0 / 3840.0, 0.0, 12_000);
            let peaks: Vec<f64> = heights
                .windows(3)
                .filter(|w| w[1] > 0.1 && w[1] >= w[0] && w[1] > w[2])
                .map(|w| w[1] - 0.1)
                .collect();
            assert!(peaks.len() >= 3, "{peaks:?}");
            (peaks[0] / peaks[2]).ln() / 2.0
        };
        let ratio = 0.1;
        let damped = decrement(2.0 * ratio / OMEGA);
        let free = decrement(0.0);
        let expected = std::f64::consts::TAU * ratio / (1.0 - ratio * ratio).sqrt();
        println!("attach damping: decrement {damped}, undamped {free}, expected {expected}");
        // Implicit integration damps a little on its own.
        assert!((0.0..0.05).contains(&free), "undamped decrement {free}");
        assert!(
            ((damped - free) / expected - 1.0).abs() < 0.05,
            "decrement {damped}, undamped {free}, expected {expected}"
        );
    }

    #[test]
    fn an_attachment_pulls_only_past_its_slack() {
        let slack = 0.15;
        let attachment = LearnedAttachment { slack, damping: 0.1 };
        let resting = attached_weight(
            LearnedAttachment {
                damping: 0.0,
                ..attachment
            },
            1.0 / 300.0,
            0.0,
            60,
        );
        assert!(
            resting.iter().all(|y| y.abs() < 1e-12),
            "inside the slack nothing pulls"
        );
        let hanging = attached_weight(attachment, 1.0 / 300.0, 9.81, 6000);
        let drop = 0.1 - hanging[hanging.len() - 1];
        let expected = f64::from(slack) + 0.1 * 9.81 / 10.0;
        assert!(
            (drop / expected - 1.0).abs() < 0.01,
            "drop {drop}, expected {expected}"
        );
    }

    #[test]
    fn digest_is_fnv1a_over_positions_velocities_and_steps() {
        // FNV-1a of no bytes is the offset basis; eight zero bytes follow for the step counter.
        let mut expected = FNV_OFFSET;
        for _ in 0..8 {
            expected = expected.wrapping_mul(FNV_PRIME);
        }
        assert_eq!(replay_digest(&[], &[], 0), expected);

        let positions = [[1.0_f32, 2.0, 3.0], [4.0, 5.0, 6.0]];
        let velocities = [[0.0_f32, -1.0, 0.5], [0.25, 0.0, 0.0]];
        let base = replay_digest(&positions, &velocities, 7);
        assert_eq!(base, replay_digest(&positions, &velocities, 7));
        assert_ne!(base, replay_digest(&positions, &velocities, 8));
        assert_ne!(base, replay_digest(&velocities, &positions, 7));
        let mut moved = positions;
        moved[1][2] = 6.000_001;
        assert_ne!(base, replay_digest(&moved, &velocities, 7));
    }

    #[test]
    fn constraints_pack_switched_off_bounds_as_negative() {
        let open = LearnedVertexConstraint::default().to_gpu();
        assert_eq!(open.reach_standoff, [-1.0, -1.0, 0.0, 0.0]);
        let bound = LearnedVertexConstraint {
            reach: Some(0.05),
            standoff: Some(0.0),
            normal: Vec3::Y,
        };
        assert_eq!(bound.to_gpu().reach_standoff, [0.05, 0.0, 0.0, 0.0]);
        assert_eq!(bound.to_gpu().normal, [0.0, 1.0, 0.0, 0.0]);
        assert!(bound.validate(0).is_ok());
        let broken = LearnedVertexConstraint {
            reach: Some(-0.1),
            ..bound
        };
        assert!(broken.validate(0).is_err());
    }
}
