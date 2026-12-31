// SPDX-License-Identifier: Apache-2.0
// Portions ported from Rapier (https://github.com/dimforge/rapier,
// upstream commit 475caa3ff4646fd9a796b67d14116256f4962bc7), crates/rapier3d,
// src/dynamics/joint/multibody_joint/multibody.rs and unit_multibody_joint.rs (the
// link acceleration recursion with its Coriolis and centrifugal terms, the generalized mass matrix
// from the link Jacobians, and the one-coordinate limit and motor rows).
// Copyright (c) Sébastien Crozet and the Rapier contributors, Apache License 2.0.
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use this file
// except in compliance with the License. You may obtain a copy of the License at
// http://www.apache.org/licenses/LICENSE-2.0. Unless required by applicable law or agreed to in
// writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.
//! Dynamics of an articulation: the mass matrix, forward and inverse dynamics, and the step.
//!
//! The equation of motion is `M(q) a + b(q, v) = τ − D v + rows`, with `M` the generalized mass
//! matrix (plus the armature on its diagonal), `b` the bias force (Coriolis, centrifugal and
//! gyroscopic terms, less gravity and the external wrenches), `τ` the applied joint forces, `D` the
//! joint damping, and `rows` the limit, motor and dry-friction forces.
//!
//! One substep of length `h` is: half a velocity update, the rows, the position update, the second
//! half of the velocity update at the new positions, then the rows again. Splitting the velocity
//! update around the position update keeps the energy of a tree whose mass matrix changes with its
//! pose from drifting; the second half evaluates the bias force twice so the velocity it uses is the
//! one it produces. Damping is implicit in each half. A limit row lets its coordinate close the gap
//! to the limit in one substep and no faster, so a joint stops on its limit instead of crossing it.
//!
//! The bias force is explicit, so a substep is stable only while it is short against the fastest
//! motion of the tree. Light links that carry a heavy load under tension swing sideways like a
//! plucked string, at a rate no fixed substep covers. Each substep is therefore split in halves as
//! long as the acceleration changes too much over one piece (see `SPLIT_BOUND`). A quiet tree
//! takes every substep whole.

use super::joint::{self, ArticulationError};
use super::tree::{Articulation, Link, NO_COORDINATE, link_velocities};
use crate::det_math::DetMath;
use crate::float::{det_clamp, det_clamp_f64, det_max_f64};
use crate::linalg::{Mat3, Vec3};

/// The inputs of [`Articulation::step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StepInput {
    /// Length of the step, in seconds.
    pub dt: f32,
    /// Number of equal substeps the step is cut into. A substep too long for the motion of the tree
    /// is split further, into at most 64 pieces.
    pub substeps: u32,
    /// Gravity, in the world.
    pub gravity: Vec3,
    /// Sweeps over the limit, motor and friction rows in each of the two row solves of a substep.
    /// While the sweeps leave a coordinate moving past a limit, more are added, up to 124.
    pub iterations: u32,
    /// Fraction of a limit violation removed per substep, from 0 to 1. A joint that reaches a limit
    /// under its own motion stops on it whatever this value; the fraction only sets how fast a
    /// joint that starts outside its limits is brought back. The coordinate is moved directly, so
    /// the way back adds no momentum.
    pub limit_correction: f32,
}

impl StepInput {
    /// A step of `dt` seconds in `substeps` substeps under `gravity`, with 4 row sweeps and a limit
    /// correction of 0.2.
    #[must_use]
    pub const fn new(dt: f32, substeps: u32, gravity: Vec3) -> Self {
        Self {
            dt,
            substeps,
            gravity,
            iterations: 4,
            limit_correction: 0.2,
        }
    }
}

/// A limit violation under this size (radians or meters) is closed in one go, so the geometric
/// way back never runs down into denormal numbers.
const LIMIT_SNAP: f32 = 1.0e-6;

/// How often a substep can be halved: its shortest piece is `h / 2^MAX_SPLIT`.
const MAX_SPLIT: u32 = 6;

/// The largest `(ω h)⁴` a piece of a substep may have, `(0.05 rad)⁴`.
///
/// `ω² = |Δa| / |Δq|` estimates the fastest motion from the change of the acceleration over the
/// displacement of the piece, both in the norm of the mass matrix. The splitting is stable up to
/// `ω h = 2`; the bound sits far below it because it also sets how well the energy is kept.
const SPLIT_BOUND: f64 = 6.25e-6;

/// Two pieces are joined again once `(ω h)⁴` is under this fraction of [`SPLIT_BOUND`]. Joining
/// doubles `ω h`, so this stays under `1/16`.
const JOIN_FRACTION: f64 = 0.0256;

/// The distance (radians or meters) past a limit the row velocities may still carry a coordinate
/// in one step when the sweeps stop.
const LIMIT_SETTLED: f64 = 1.0e-5;

/// The most extra sweeps that settle the limit rows.
const LIMIT_SWEEPS: u32 = 124;

pub(super) fn dot6(column: [f32; 6], wrench: [f64; 6]) -> f64 {
    let mut sum = 0.0;
    for (a, b) in column.iter().zip(&wrench) {
        sum += f64::from(*a) * b;
    }
    sum
}

/// `inertia * v` in `f64`.
pub(super) fn inertia_mul(inertia: Mat3, v: [f64; 3]) -> [f64; 3] {
    let [x, y, z] = v;
    let (cx, cy, cz) = (inertia.cx, inertia.cy, inertia.cz);
    [
        f64::from(cx.x) * x + f64::from(cy.x) * y + f64::from(cz.x) * z,
        f64::from(cx.y) * x + f64::from(cy.y) * y + f64::from(cz.y) * z,
        f64::from(cx.z) * x + f64::from(cy.z) * y + f64::from(cz.z) * z,
    ]
}

/// The generalized force that gives the tree the generalized acceleration `accel` (zero when
/// `None`) at its current pose and link velocities: `M accel + b`.
///
/// A recursive Newton-Euler pass from the root to the leaves finds each link's acceleration, then
/// the wrench that acceleration needs is projected on the joints through the link Jacobian. With
/// `s02` from the parent's center of mass to the joint and `s23` from the joint to the link's:
///
/// ```text
/// α = α_p + ω_p × ω_J + Σ angular axis · a
/// c̈ = c̈_p + α_p × s02 + ω_p × (ω_p × s02) + 2 ω_p × v_J + Σ linear axis · a
///        + α × s23 + ω × (ω × s23)
/// F = m (c̈ − g) − f_ext,   N = I α + ω × I ω − n_ext
/// ```
fn generalized_force(
    links: &mut [Link],
    anc: &[u32],
    axis_world: &[Vec3],
    jac: &[[f32; 6]],
    gravity: Vec3,
    accel: Option<&[f32]>,
    out: &mut [f64],
) {
    let nv = out.len();
    out.fill(0.0);
    for i in 0..links.len() {
        let (done, rest) = links.split_at_mut(i);
        let Some(link) = rest.first_mut() else {
            break;
        };
        let (p_acc_lin, p_acc_ang, p_omega, p_com) = link
            .parent
            .and_then(|p| done.get(p))
            .map_or((Vec3::ZERO, Vec3::ZERO, Vec3::ZERO, Vec3::ZERO), |l| {
                (l.acc_lin, l.acc_ang, l.omega, l.com)
            });
        let kind = link.def.joint.kind;
        let mut joint_acc_lin = Vec3::ZERO;
        let mut joint_acc_ang = Vec3::ZERO;
        if let Some(accel) = accel {
            let dofs = link.dof..link.dof + link.ndof;
            for (k, (axis, a)) in axis_world[dofs.clone()].iter().zip(&accel[dofs]).enumerate() {
                if kind.is_angular(k) {
                    joint_acc_ang += axis.scale(*a);
                } else {
                    joint_acc_lin += axis.scale(*a);
                }
            }
        }
        let s02 = link.anchor - p_com;
        let s23 = link.com - link.anchor;
        let acc_ang = p_acc_ang + p_omega.cross(link.joint_ang) + joint_acc_ang;
        let acc_lin = p_acc_lin
            + p_acc_ang.cross(s02)
            + p_omega.cross(p_omega.cross(s02))
            + 2.0 * p_omega.cross(link.joint_lin)
            + joint_acc_lin
            + acc_ang.cross(s23)
            + link.omega.cross(link.omega.cross(s23));
        link.acc_lin = acc_lin;
        link.acc_ang = acc_ang;

        let force = (acc_lin - gravity).scale(link.def.mass) - link.force;
        let torque =
            link.inertia.mul_v(acc_ang) + link.omega.cross(link.inertia.mul_v(link.omega)) - link.torque;
        let wrench = [
            f64::from(force.x),
            f64::from(force.y),
            f64::from(force.z),
            f64::from(torque.x),
            f64::from(torque.y),
            f64::from(torque.z),
        ];
        let columns = &jac[i * nv..(i + 1) * nv];
        for &c in &anc[link.anc_start..link.anc_start + link.anc_len] {
            let c = c as usize;
            out[c] += dot6(columns[c], wrench);
        }
    }
}

/// `xᵀ M x` for the row-major symmetric matrix `mass`.
fn mass_norm_squared(mass: &[f64], x: &[f64]) -> f64 {
    let mut sum = 0.0;
    for (row, a) in mass.chunks_exact(x.len().max(1)).zip(x) {
        let mut product = 0.0;
        for (m, b) in row.iter().zip(x) {
            product += m * b;
        }
        sum += a * product;
    }
    sum
}

/// The velocity bias of a one-sided limit row with gap `gap` (positive inside the limit).
///
/// Inside, the row lets the coordinate close the gap in exactly one substep and no faster. Outside,
/// it only stops further motion; the position is brought back apart from the velocities.
fn limit_bias(gap: f64, inv_h: f64) -> f64 {
    if gap > 0.0 { gap * inv_h } else { 0.0 }
}

impl Articulation {
    /// Fills the mass matrix `M = Σ Jᵀ diag(m, I) J` over the links, plus the armature.
    pub(super) fn compute_mass(&mut self) {
        let nv = self.v.len();
        self.mass.fill(0.0);
        for (i, link) in self.links.iter().enumerate() {
            let m = f64::from(link.def.mass);
            let dofs = &self.anc[link.anc_start..link.anc_start + link.anc_len];
            let columns = &self.jac[i * nv..(i + 1) * nv];
            for (a, &c) in dofs.iter().enumerate() {
                let c = c as usize;
                let [lx, ly, lz, wx, wy, wz] = columns[c].map(f64::from);
                let [nx, ny, nz] = inertia_mul(link.inertia, [wx, wy, wz]);
                let weighted = [m * lx, m * ly, m * lz, nx, ny, nz];
                for &r in &dofs[..=a] {
                    let r = r as usize;
                    self.mass[c * nv + r] += dot6(columns[r], weighted);
                }
            }
        }
        for c in 0..nv {
            for r in 0..c {
                self.mass[r * nv + c] = self.mass[c * nv + r];
            }
            self.mass[c * nv + c] += f64::from(self.axes[c].armature);
        }
    }

    /// Factors the mass matrix with `damping_h` times each axis damping added to the diagonal, which
    /// makes the damping implicit over a velocity update of that length.
    pub(super) fn factor_mass(&mut self, damping_h: f64) {
        self.factor.load(&self.mass);
        for (c, axis) in self.axes.iter().enumerate() {
            self.factor.add_diagonal(c, damping_h * f64::from(axis.damping));
        }
        self.factor.decompose();
    }

    /// Leaves in `rhs` the generalized acceleration at the current pose and link velocities, with
    /// the damping force taken at the generalized velocity `v`. Needs a current factorization.
    pub(super) fn accelerations(&mut self, gravity: Vec3) {
        generalized_force(
            &mut self.links,
            &self.anc,
            &self.axis_world,
            &self.jac,
            gravity,
            None,
            &mut self.rhs,
        );
        let state = self.axes.iter().zip(self.tau.iter().zip(&self.v));
        for (rhs, (axis, (tau, v))) in self.rhs.iter_mut().zip(state) {
            let damping = f64::from(axis.damping) * f64::from(*v);
            *rhs = f64::from(*tau) - *rhs - damping;
        }
        self.factor.solve(&mut self.rhs);
        if self.rhs.iter().any(|a| !a.is_finite()) {
            self.rhs.fill(0.0);
        }
    }

    /// The generalized mass matrix at the current pose: row-major, [`Articulation::dof_count`]
    /// squared, symmetric, with each axis armature on the diagonal.
    pub fn mass_matrix(&mut self) -> &[f64] {
        self.compute_mass();
        &self.mass
    }

    /// The kinetic energy of the links. Armature is not counted.
    #[must_use]
    pub fn kinetic_energy(&self) -> f64 {
        let mut energy = 0.0;
        for link in &self.links {
            let v = link.vel.to_array().map(f64::from);
            let w = link.omega.to_array().map(f64::from);
            let iw = inertia_mul(link.inertia, w);
            let linear = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
            let angular = w[0] * iw[0] + w[1] * iw[1] + w[2] * iw[2];
            energy += 0.5 * (f64::from(link.def.mass) * linear + angular);
        }
        energy
    }

    /// The potential energy of the links under `gravity`, zero with every center of mass at the
    /// world origin.
    #[must_use]
    pub fn potential_energy(&self, gravity: Vec3) -> f64 {
        let g = gravity.to_array().map(f64::from);
        let mut energy = 0.0;
        for link in &self.links {
            let c = link.com.to_array().map(f64::from);
            energy -= f64::from(link.def.mass) * (g[0] * c[0] + g[1] * c[1] + g[2] * c[2]);
        }
        energy
    }

    /// Forward dynamics: writes to `out` the generalized acceleration the applied joint forces, the
    /// external wrenches, `gravity` and the joint damping produce at the current state. Limits,
    /// motors and dry friction are left out.
    ///
    /// # Errors
    ///
    /// [`ArticulationError::LengthMismatch`] when `out` does not hold one value per degree of
    /// freedom.
    pub fn forward_dynamics(&mut self, gravity: Vec3, out: &mut [f32]) -> Result<(), ArticulationError> {
        let nv = self.v.len();
        if out.len() != nv {
            return Err(ArticulationError::LengthMismatch {
                expected: nv,
                got: out.len(),
            });
        }
        self.compute_mass();
        self.factor_mass(0.0);
        self.accelerations(gravity);
        for (o, a) in out.iter_mut().zip(&self.rhs) {
            *o = *a as f32;
        }
        Ok(())
    }

    /// Inverse dynamics: writes to `out` the joint forces that give the generalized acceleration
    /// `accel` at the current state, under `gravity`, the external wrenches and the joint damping.
    /// Limits, motors and dry friction are left out.
    ///
    /// # Errors
    ///
    /// [`ArticulationError::LengthMismatch`] when `accel` or `out` does not hold one value per
    /// degree of freedom; [`ArticulationError::NotFinite`] when `accel` holds a non-finite value.
    pub fn inverse_dynamics(
        &mut self,
        gravity: Vec3,
        accel: &[f32],
        out: &mut [f32],
    ) -> Result<(), ArticulationError> {
        let nv = self.v.len();
        for len in [accel.len(), out.len()] {
            if len != nv {
                return Err(ArticulationError::LengthMismatch {
                    expected: nv,
                    got: len,
                });
            }
        }
        if accel.iter().any(|a| !a.is_finite()) {
            return Err(ArticulationError::NotFinite);
        }
        generalized_force(
            &mut self.links,
            &self.anc,
            &self.axis_world,
            &self.jac,
            gravity,
            Some(accel),
            &mut self.rhs,
        );
        for (c, o) in out.iter_mut().enumerate() {
            let axis = &self.axes[c];
            let armature = f64::from(axis.armature) * f64::from(accel[c]);
            let damping = f64::from(axis.damping) * f64::from(self.v[c]);
            *o = (self.rhs[c] + armature + damping) as f32;
        }
        Ok(())
    }

    /// The force (or torque) the motor of `dof` applied in the last substep, along the axis.
    #[must_use]
    pub fn motor_force(&self, dof: usize) -> f32 {
        (self.impulses[dof].motor * self.impulse_rate) as f32
    }

    /// The force (or torque) the limits of `dof` applied in the last substep, along the axis:
    /// positive from the lower limit, negative from the upper.
    #[must_use]
    pub fn limit_force(&self, dof: usize) -> f32 {
        let impulses = &self.impulses[dof];
        ((impulses.lower - impulses.upper) * self.impulse_rate) as f32
    }

    /// The dry friction force (or torque) on `dof` in the last substep, along the axis.
    #[must_use]
    pub fn friction_force(&self, dof: usize) -> f32 {
        (self.impulses[dof].friction * self.impulse_rate) as f32
    }

    /// Advances the articulation by `input.dt`.
    ///
    /// The applied joint forces and external wrenches act through the whole step. `math` supplies
    /// every sine, cosine and arc tangent, so a step gives the same bits wherever that provider
    /// does. Nothing is allocated. A step with a `dt` that is not positive and finite, or with no
    /// substeps, does nothing.
    pub fn step(&mut self, input: &StepInput, math: &dyn DetMath) {
        let _span = tracing::trace_span!("articulation_step").entered();
        let usable = input.dt > 0.0 && input.dt.is_finite();
        if !usable || input.substeps == 0 {
            return;
        }
        let whole = input.dt / input.substeps as f32;
        let correction = det_clamp(input.limit_correction, 0.0, 1.0);

        self.compute_mass();
        // The piece length whose damping the current factorization holds, zero for none.
        let mut factored = 0.0;
        for _ in 0..input.substeps {
            // Progress through the substep and the current piece, in units of the shortest piece.
            let mut done = 0;
            let mut split = 0;
            while done < 1 << MAX_SPLIT {
                let piece = 1 << (MAX_SPLIT - split);
                let h = whole / (1_u32 << split) as f32;
                let last = done + piece == 1 << MAX_SPLIT;
                let correction = if last { correction } else { 0.0 };
                if factored != h {
                    self.factor_mass(0.5 * f64::from(h));
                }
                factored = h;
                let change = self.advance(h, input, correction, math);
                if change > SPLIT_BOUND && split < MAX_SPLIT {
                    self.take_back(math);
                    factored = 0.0;
                    split += 1;
                    continue;
                }
                self.solve_rows(0.5 * f64::from(h), 1.0 / f64::from(h), input.iterations);
                link_velocities(&mut self.links, &self.axis_world, &self.v);
                done += piece;
                if split > 0 && done % (2 * piece) == 0 && change < JOIN_FRACTION * SPLIT_BOUND {
                    split -= 1;
                }
            }
        }
    }

    /// Runs one piece of a substep, of length `h`, up to the row solve that ends it, and returns
    /// `(ω h)⁴` for the fastest motion seen in it (see [`SPLIT_BOUND`]).
    ///
    /// Needs the mass matrix of the current pose factored for half of `h`, and leaves the one of the
    /// new pose factored the same way.
    /// [`Articulation::take_back`] undoes the piece.
    fn advance(&mut self, h: f32, input: &StepInput, correction: f32, math: &dyn DetMath) -> f64 {
        let half = 0.5 * f64::from(h);
        let inv_h = 1.0 / f64::from(h);
        self.q_start.copy_from_slice(&self.q);
        self.v_start.copy_from_slice(&self.v);
        self.set_impulse_rate(2.0 * inv_h);

        // First half of the velocity update, at the old positions.
        self.accelerations(input.gravity);
        self.half_velocity(half);
        self.remove_damping();
        self.v.copy_from_slice(&self.v_half);
        self.solve_rows(half, inv_h, input.iterations);
        if !self.row_dofs.is_empty() {
            // A row can stop a joint at once. That jump is no fast motion, so the change of the
            // acceleration is counted from after it.
            link_velocities(&mut self.links, &self.axis_world, &self.v);
            self.accelerations(input.gravity);
            self.remove_damping();
        }
        self.accel_start.copy_from_slice(&self.rhs);

        // Positions, then everything that depends on them.
        for link in &self.links {
            let kind = link.def.joint.kind;
            let dofs = link.dof..link.dof + link.ndof;
            for (d, v) in self.disp[dofs.clone()].iter_mut().zip(&self.v[dofs.clone()]) {
                *d = h * *v;
            }
            let coords = link.coord..link.coord + kind.coordinate_count();
            joint::advance(kind, &mut self.q[coords], &self.disp[dofs], math);
        }
        self.restore_limits(correction);
        self.update_kinematics(math);
        self.compute_mass();
        self.factor_mass(half);

        // Second half, with the bias taken at the velocity this half ends on.
        self.accelerations(input.gravity);
        self.half_velocity(half);
        link_velocities(&mut self.links, &self.axis_world, &self.v_half);
        self.accelerations(input.gravity);
        self.half_velocity(half);
        self.remove_damping();
        self.v.copy_from_slice(&self.v_half);

        let h4 = 16.0 * half * half * half * half;
        for (work, d) in self.vel_work.iter_mut().zip(&self.disp) {
            *work = f64::from(*d);
        }
        let moved = mass_norm_squared(&self.mass, &self.vel_work);
        let from_rest = h4 * mass_norm_squared(&self.mass, &self.accel_start);
        for (a, start) in self.rhs.iter_mut().zip(&self.accel_start) {
            *a -= start;
        }
        let change = h4 * mass_norm_squared(&self.mass, &self.rhs);
        let scale = moved + from_rest;
        if scale > 0.0 { change / scale } else { 0.0 }
    }

    /// Puts the tree back where the last [`Articulation::advance`] started. The row impulses stay:
    /// they only seed the next solve.
    fn take_back(&mut self, math: &dyn DetMath) {
        self.q.copy_from_slice(&self.q_start);
        self.v.copy_from_slice(&self.v_start);
        self.update_kinematics(math);
        self.compute_mass();
    }

    /// Leaves in `v_half` the velocity after `half` seconds at the acceleration in `rhs`.
    fn half_velocity(&mut self, half: f64) {
        for (out, (v, a)) in self.v_half.iter_mut().zip(self.v.iter().zip(&self.rhs)) {
            *out = (f64::from(*v) + half * a) as f32;
        }
    }

    /// Takes the joint damping out of the acceleration that [`Articulation::accelerations`] left in
    /// `rhs`, while `v` is still the velocity it was computed for. Damping is implicit and stable at any step length, so it must not split a substep.
    fn remove_damping(&mut self) {
        if self.axes.iter().all(|axis| axis.damping <= 0.0) {
            return;
        }
        for (work, (axis, v)) in self.vel_work.iter_mut().zip(self.axes.iter().zip(&self.v)) {
            *work = f64::from(axis.damping) * f64::from(*v);
        }
        self.factor.solve(&mut self.vel_work);
        for (a, damping) in self.rhs.iter_mut().zip(&self.vel_work) {
            *a += damping;
        }
    }

    /// Row impulses are kept per half piece of a substep; rescales the warm start when `rate`, the
    /// reciprocal of that time, changes.
    fn set_impulse_rate(&mut self, rate: f64) {
        if self.impulse_rate == rate {
            return;
        }
        let scale = if self.impulse_rate > 0.0 {
            self.impulse_rate / rate
        } else {
            0.0
        };
        for impulses in &mut self.impulses {
            impulses.motor *= scale;
            impulses.friction *= scale;
            impulses.lower *= scale;
            impulses.upper *= scale;
        }
        self.impulse_rate = rate;
    }

    /// Moves each coordinate that lies outside its limits back toward them by the fraction
    /// `correction` of the violation.
    ///
    /// The limit rows keep a coordinate that is inside its limits from leaving them, so this acts
    /// only on a pose that was set outside. Moving the coordinate, rather than pushing it with a
    /// velocity, leaves the momentum of the tree alone.
    pub(super) fn restore_limits(&mut self, correction: f32) {
        let active = correction > 0.0;
        if !active {
            return;
        }
        for (axis, &coordinate) in self.axes.iter().zip(&self.dof_coord) {
            if !axis.enable_limit || coordinate == NO_COORDINATE {
                continue;
            }
            let q = &mut self.q[coordinate as usize];
            if *q < axis.lower {
                let back = axis.lower - *q;
                *q = if back < LIMIT_SNAP {
                    axis.lower
                } else {
                    *q + correction * back
                };
            } else if *q > axis.upper {
                let back = *q - axis.upper;
                *q = if back < LIMIT_SNAP {
                    axis.upper
                } else {
                    *q - correction * back
                };
            }
        }
    }

    /// Solves the dry friction, motor and limit rows on the generalized velocity.
    ///
    /// Each row acts on one coordinate, so its Jacobian is a unit vector, its effective mass is the
    /// reciprocal of a diagonal entry of the inverse mass matrix, and an impulse on it changes the
    /// velocity by a column of that inverse. Rows are swept in dof order, per dof friction, motor,
    /// lower limit, upper limit, starting from the impulses of the previous solve.
    ///
    /// Limits that push on each other through the mass matrix can need many sweeps, so the sweeps go
    /// on until no coordinate is left moving past a limit.
    fn solve_rows(&mut self, half: f64, inv_h: f64, iterations: u32) {
        self.build_rows();
        self.sweep_rows(half, inv_h, iterations, true);
        for _ in 0..LIMIT_SWEEPS {
            if self.limits_settled(inv_h) {
                break;
            }
            self.sweep_rows(half, inv_h, 1, false);
        }
    }

    /// Whether the generalized velocity takes no coordinate further than [`LIMIT_SETTLED`] past a
    /// limit in one step of length `1 / inv_h`.
    fn limits_settled(&self, inv_h: f64) -> bool {
        let slack = LIMIT_SETTLED * inv_h;
        self.row_dofs.iter().all(|&c| {
            let c = c as usize;
            let axis = &self.axes[c];
            let coordinate = self.dof_coord[c];
            if !axis.enable_limit || coordinate == NO_COORDINATE {
                return true;
            }
            let position = f64::from(self.q[coordinate as usize]);
            let speed = f64::from(self.v[c]);
            let below = -speed - limit_bias(position - f64::from(axis.lower), inv_h);
            let above = speed - limit_bias(f64::from(axis.upper) - position, inv_h);
            below <= slack && above <= slack
        })
    }

    /// Lists the degrees of freedom that carry a row and fills, per row, the column of the inverse
    /// mass matrix its impulse acts through. Needs a current factorization, and holds until the
    /// next one. The stored impulse of a row that no longer exists is dropped.
    pub(super) fn build_rows(&mut self) {
        let nv = self.v.len();
        self.row_dofs.clear();
        for c in 0..nv {
            let axis = &self.axes[c];
            let impulses = &mut self.impulses[c];
            let friction = axis.friction > 0.0;
            let motor = axis.enable_motor && axis.max_motor_force > 0.0;
            let limit = axis.enable_limit && self.dof_coord[c] != NO_COORDINATE;
            if !friction {
                impulses.friction = 0.0;
            }
            if !motor {
                impulses.motor = 0.0;
            }
            if !limit {
                impulses.lower = 0.0;
                impulses.upper = 0.0;
            }
            if friction || motor || limit {
                self.row_dofs.push(c as u32);
            }
        }
        for (r, &c) in self.row_dofs.iter().enumerate() {
            let c = c as usize;
            let column = &mut self.row_w[r * nv..(r + 1) * nv];
            column.fill(0.0);
            column[c] = 1.0;
            self.factor.solve(column);
        }
    }

    /// Sweeps the rows listed by [`Articulation::build_rows`] `iterations` times.
    ///
    /// `span` is the time one accumulated impulse covers: a force bound times `span` is the impulse
    /// bound. With `warm` the accumulated impulses of the previous solve are applied to the
    /// velocity first; without it they are taken as already applied, so several sweeps inside one
    /// substep keep clamping one running total.
    pub(super) fn sweep_rows(&mut self, span: f64, inv_h: f64, iterations: u32, warm: bool) {
        let nv = self.v.len();
        if self.row_dofs.is_empty() {
            return;
        }

        for (work, v) in self.vel_work.iter_mut().zip(&self.v) {
            *work = f64::from(*v);
        }
        if warm {
            for (r, &c) in self.row_dofs.iter().enumerate() {
                let column = &self.row_w[r * nv..(r + 1) * nv];
                let impulses = &self.impulses[c as usize];
                let warm = impulses.friction + impulses.motor + impulses.lower - impulses.upper;
                for (v, w) in self.vel_work.iter_mut().zip(column.iter()) {
                    *v += w * warm;
                }
            }
        }

        for _ in 0..iterations {
            for (r, &c) in self.row_dofs.iter().enumerate() {
                let c = c as usize;
                let column = &self.row_w[r * nv..(r + 1) * nv];
                let response = column[c];
                if response.is_nan() || response <= 0.0 {
                    continue;
                }
                let effective_mass = 1.0 / response;
                let axis = &self.axes[c];
                let impulses = &mut self.impulses[c];
                let mut speed = self.vel_work[c];
                let mut total = 0.0;

                if axis.friction > 0.0 {
                    let bound = f64::from(axis.friction) * span;
                    let wanted = impulses.friction - effective_mass * speed;
                    let next = det_clamp_f64(wanted, -bound, bound);
                    let delta = next - impulses.friction;
                    impulses.friction = next;
                    speed += response * delta;
                    total += delta;
                }
                if axis.enable_motor && axis.max_motor_force > 0.0 {
                    let bound = f64::from(axis.max_motor_force) * span;
                    let wanted = impulses.motor - effective_mass * (speed - f64::from(axis.motor_speed));
                    let next = det_clamp_f64(wanted, -bound, bound);
                    let delta = next - impulses.motor;
                    impulses.motor = next;
                    speed += response * delta;
                    total += delta;
                }
                let coordinate = self.dof_coord[c];
                if axis.enable_limit && coordinate != NO_COORDINATE {
                    let position = f64::from(self.q[coordinate as usize]);
                    let gap = position - f64::from(axis.lower);
                    let bias = limit_bias(gap, inv_h);
                    let next = det_max_f64(impulses.lower - effective_mass * (speed + bias), 0.0);
                    let delta = next - impulses.lower;
                    impulses.lower = next;
                    speed += response * delta;
                    total += delta;

                    let gap = f64::from(axis.upper) - position;
                    let bias = limit_bias(gap, inv_h);
                    let next = det_max_f64(impulses.upper - effective_mass * (bias - speed), 0.0);
                    let delta = next - impulses.upper;
                    impulses.upper = next;
                    total -= delta;
                }
                if total != 0.0 {
                    for (v, w) in self.vel_work.iter_mut().zip(column) {
                        *v += w * total;
                    }
                }
            }
        }
        for (v, work) in self.v.iter_mut().zip(&self.vel_work) {
            *v = *work as f32;
        }
    }
}
