// SPDX-License-Identifier: Apache-2.0
// Portions ported from Rapier (https://github.com/dimforge/rapier,
// upstream commit 475caa3ff4646fd9a796b67d14116256f4962bc7), crates/rapier3d,
// src/dynamics/joint/multibody_joint/multibody_ik.rs (the damped least squares
// iteration and its options).
// Copyright (c) Sébastien Crozet and the Rapier contributors, Apache License 2.0.
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use this file
// except in compliance with the License. You may obtain a copy of the License at
// http://www.apache.org/licenses/LICENSE-2.0. Unless required by applicable law or agreed to in
// writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.
//! Inverse kinematics by damped least squares.
//!
//! With limits respected, a joint that stands on a limit and is pushed further out is held for the
//! iteration and the step is solved again without it, so the other joints take over its share. A
//! step that would end further from the target is halved until it does not.

use super::joint;
use super::tree::{Articulation, NO_COORDINATE};
use crate::det_math::DetMath;
use crate::float::det_clamp;
use crate::linalg::{Transform, Vec3};

/// Settings of [`Articulation::inverse_kinematics`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IkOptions {
    /// Damping of the least squares step. Larger values take smaller, steadier steps and behave
    /// near a singular pose; smaller values converge in fewer iterations.
    pub damping: f32,
    /// The most iterations to run.
    pub max_iterations: u32,
    /// Which world axes of the target to reach: any of [`IkOptions::LINEAR_X`] to
    /// [`IkOptions::ANGULAR_Z`]. The link is free along the others.
    pub constrained_axes: u8,
    /// The search stops once the position error is at most this, in meters, and the rotation error
    /// is within [`IkOptions::epsilon_angular`].
    pub epsilon_linear: f32,
    /// The rotation error to stop at, in radians.
    pub epsilon_angular: f32,
    /// Keeps every limited coordinate inside its limits after each iteration. The remaining error
    /// then never grows from one iteration to the next.
    pub respect_limits: bool,
}

impl IkOptions {
    /// Reach the target's x position.
    pub const LINEAR_X: u8 = 1;
    /// Reach the target's y position.
    pub const LINEAR_Y: u8 = 1 << 1;
    /// Reach the target's z position.
    pub const LINEAR_Z: u8 = 1 << 2;
    /// Remove the rotation error about the world x axis.
    pub const ANGULAR_X: u8 = 1 << 3;
    /// Remove the rotation error about the world y axis.
    pub const ANGULAR_Y: u8 = 1 << 4;
    /// Remove the rotation error about the world z axis.
    pub const ANGULAR_Z: u8 = 1 << 5;
    /// Reach the target's position and leave the rotation free.
    pub const POSITION: u8 = Self::LINEAR_X | Self::LINEAR_Y | Self::LINEAR_Z;
    /// Reach the target's position and rotation.
    pub const ALL: u8 = Self::POSITION | Self::ANGULAR_X | Self::ANGULAR_Y | Self::ANGULAR_Z;
}

impl Default for IkOptions {
    fn default() -> Self {
        Self {
            damping: 1.0,
            max_iterations: 10,
            constrained_axes: Self::ALL,
            epsilon_linear: 1.0e-3,
            epsilon_angular: 1.0e-3,
            respect_limits: false,
        }
    }
}

/// What [`Articulation::inverse_kinematics`] did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IkOutcome {
    /// Iterations run.
    pub iterations: u32,
    /// Remaining position error on the constrained axes, in meters.
    pub linear_error: f32,
    /// Remaining rotation error on the constrained axes, in radians.
    pub angular_error: f32,
    /// Whether both errors are within their tolerances.
    pub converged: bool,
}

/// How often a step that ends further from the target is halved before it is given up.
const STEP_HALVINGS: u32 = 10;

/// `v` with the components whose bit (x = 1, y = 2, z = 4) is clear in `mask` set to zero.
fn masked(v: Vec3, mask: u8) -> Vec3 {
    let keep = |bit: u8, x: f32| if mask & bit == 0 { 0.0 } else { x };
    Vec3::new(keep(1, v.x), keep(2, v.y), keep(4, v.z))
}

impl Articulation {
    /// Moves the joints between the root and `link` so the frame of `link` reaches the world pose
    /// `target`, leaving the generalized velocity as it is.
    ///
    /// Each iteration moves the joints by `Jᵀ (J Jᵀ + damping² I)⁻¹ e`, with `J` the Jacobian of the
    /// link frame and `e` the remaining pose error on the constrained axes. With
    /// [`IkOptions::respect_limits`], `J` leaves out the joints a limit stops. Nothing is allocated.
    ///
    /// # Panics
    ///
    /// When `link` is not below [`Articulation::link_count`].
    pub fn inverse_kinematics(
        &mut self,
        link: usize,
        target: Transform,
        options: &IkOptions,
        math: &dyn DetMath,
    ) -> IkOutcome {
        let target = Transform {
            p: target.p,
            q: target.q.normalize(),
        };
        let mut outcome = IkOutcome {
            iterations: 0,
            linear_error: 0.0,
            angular_error: 0.0,
            converged: false,
        };
        if options.respect_limits && options.max_iterations > 0 {
            // A joint that starts outside its limits is put on them before the error is measured.
            self.disp.fill(0.0);
            self.ik_move(link, options, math);
        }
        let (mut linear, mut angular) = self.ik_error(link, target, options, math);
        loop {
            outcome.linear_error = linear.length();
            outcome.angular_error = angular.length();
            outcome.converged = outcome.linear_error <= options.epsilon_linear
                && outcome.angular_error <= options.epsilon_angular;
            if outcome.converged || outcome.iterations >= options.max_iterations {
                break;
            }
            outcome.iterations += 1;

            let error = [linear.x, linear.y, linear.z, angular.x, angular.y, angular.z].map(f64::from);
            self.held.fill(false);
            loop {
                self.ik_step(link, error, options);
                if !options.respect_limits || !self.hold_at_limits(link) {
                    break;
                }
            }

            self.q_start.copy_from_slice(&self.q);
            let before = linear.length_squared() + angular.length_squared();
            let mut halvings = 0;
            loop {
                self.ik_move(link, options, math);
                (linear, angular) = self.ik_error(link, target, options, math);
                let after = linear.length_squared() + angular.length_squared();
                if !options.respect_limits || after <= before {
                    break;
                }
                self.q.copy_from_slice(&self.q_start);
                if halvings == STEP_HALVINGS {
                    self.update_kinematics(math);
                    (linear, angular) = self.ik_error(link, target, options, math);
                    break;
                }
                halvings += 1;
                for d in &mut self.disp {
                    *d *= 0.5;
                }
            }
        }
        outcome
    }

    /// The position and rotation error of the frame of `link` on the constrained axes.
    fn ik_error(
        &self,
        link: usize,
        target: Transform,
        options: &IkOptions,
        math: &dyn DetMath,
    ) -> (Vec3, Vec3) {
        let pose = self.links[link].pose;
        let mask = options.constrained_axes;
        let rotation = joint::log_rotation(target.q.mul_quat(pose.q.conjugate()), math);
        (masked(target.p - pose.p, mask), masked(rotation, mask >> 3))
    }

    /// Leaves in `disp` the damped least squares step for the pose error `error` of `link`, with the
    /// degrees of freedom in `held` left where they are.
    fn ik_step(&mut self, link: usize, error: [f64; 6], options: &IkOptions) {
        let nv = self.v.len();
        let mask = options.constrained_axes;
        let damping_sq = f64::from(options.damping) * f64::from(options.damping);
        let target_link = &self.links[link];
        // The Jacobian is kept at the center of mass; move its linear part to the frame origin
        // and drop the rows of the free axes.
        let arm = target_link.pose.p - target_link.com;
        let columns = &self.jac[link * nv..(link + 1) * nv];
        let column = |c: usize| -> [f64; 6] {
            let [lx, ly, lz, wx, wy, wz] = columns[c];
            let w = Vec3::new(wx, wy, wz);
            let lin = masked(Vec3::new(lx, ly, lz) + w.cross(arm), mask);
            let ang = masked(w, mask >> 3);
            [lin.x, lin.y, lin.z, ang.x, ang.y, ang.z].map(f64::from)
        };
        let dofs = &self.anc[target_link.anc_start..target_link.anc_start + target_link.anc_len];
        let mut system = [0.0_f64; 36];
        for &c in dofs {
            if self.held[c as usize] {
                continue;
            }
            let col = column(c as usize);
            for r in 0..6 {
                for s in 0..6 {
                    system[r * 6 + s] += col[r] * col[s];
                }
            }
        }
        for r in 0..6 {
            system[r * 6 + r] += damping_sq;
        }
        let mut step = error;
        self.ik_factor.load(&system);
        self.ik_factor.decompose();
        self.ik_factor.solve(&mut step);
        for &c in dofs {
            let c = c as usize;
            let mut sum = 0.0;
            if !self.held[c] {
                for (a, b) in column(c).iter().zip(&step) {
                    sum += a * b;
                }
            }
            self.disp[c] = sum as f32;
        }
    }

    /// Marks as held every joint above `link` that stands on a limit and that `disp` pushes further
    /// out, and returns whether there was a new one.
    fn hold_at_limits(&mut self, link: usize) -> bool {
        let link = &self.links[link];
        let mut found = false;
        for &c in &self.anc[link.anc_start..link.anc_start + link.anc_len] {
            let c = c as usize;
            let axis = &self.axes[c];
            let coordinate = self.dof_coord[c];
            if !axis.enable_limit || coordinate == NO_COORDINATE || self.held[c] {
                continue;
            }
            let (x, d) = (self.q[coordinate as usize], self.disp[c]);
            if (d < 0.0 && x <= axis.lower) || (d > 0.0 && x >= axis.upper) {
                self.held[c] = true;
                found = true;
            }
        }
        found
    }

    /// Moves the joints between the root and `link` by `disp`, inside their limits when asked.
    fn ik_move(&mut self, link: usize, options: &IkOptions, math: &dyn DetMath) {
        let mut cursor = Some(link);
        while let Some(index) = cursor {
            let l = &self.links[index];
            let kind = l.def.joint.kind;
            let dofs = l.dof..l.dof + l.ndof;
            let coords = l.coord..l.coord + kind.coordinate_count();
            joint::advance(kind, &mut self.q[coords], &self.disp[dofs.clone()], math);
            if options.respect_limits {
                for c in dofs {
                    let axis = &self.axes[c];
                    let coordinate = self.dof_coord[c];
                    if axis.enable_limit && coordinate != NO_COORDINATE {
                        let x = &mut self.q[coordinate as usize];
                        *x = det_clamp(*x, axis.lower, axis.upper);
                    }
                }
            }
            cursor = l.parent;
        }
        self.update_kinematics(math);
    }
}
