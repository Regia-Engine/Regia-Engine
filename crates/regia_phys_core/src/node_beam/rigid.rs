// SPDX-License-Identifier: MPL-2.0
//! The rigid body a frame stands for: its best-fit rigid motion, and impulses and velocity changes
//! taken from a rigid body and spread over the nodes.
//!
//! The fitted body has the frame's mass, center of mass, momentum and angular momentum, so handing
//! the fit to a rigid body solver and taking that solver's impulses back through
//! [`NodeBeamFrame::apply_rigid_impulse`] neither makes nor loses mass, momentum or angular
//! momentum.

use super::NodeBeamFrame;
use super::real::{M3, V3, add, add_scaled, cross, dot, narrow, scale, solve3, sqrt64, sub, wide};
use crate::linalg::Mat3;
use crate::{Quaternion, Vec3};

/// Newton steps the rotation fit may take per frame step.
const ROTATION_STEPS: usize = 4;
/// Squared rotation step, rad², below which the fit has converged.
const ROTATION_DONE: f64 = 1.0e-24;

/// The rigid motion that best fits a frame, from [`NodeBeamFrame::rigid_fit`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RigidFit {
    /// Total mass, kg.
    pub mass: f32,
    /// Center of mass, world, m.
    pub center: Vec3,
    /// Velocity of the center of mass, m/s: momentum over mass.
    pub linear_velocity: Vec3,
    /// Angular velocity, rad/s: the one a rigid body of the frame's current shape would need to
    /// carry the frame's angular momentum. Zero when the nodes lie on one line or at one point.
    pub angular_velocity: Vec3,
    /// Inertia tensor of the current shape about the center of mass in world axes, kg·m².
    pub inertia: Mat3,
    /// Linear momentum, kg·m/s.
    pub momentum: Vec3,
    /// Angular momentum about the center of mass, kg·m²/s.
    pub angular_momentum: Vec3,
    /// The rotation that best maps the frame as built onto the frame now, in the mass-weighted
    /// least squares sense: node `i` is near `center + rotation * (built_i - built_center)`.
    pub rotation: Quaternion,
}

/// Mass, center, inertia and momenta in anchor-local `f64`.
struct Moments {
    mass: f64,
    center: V3,
    inertia: M3,
    momentum: V3,
    angular_momentum: V3,
}

impl Moments {
    /// `inertia⁻¹ v`, or zero when the inertia has a direction with next to no resistance.
    fn spin_for(&self, v: V3) -> V3 {
        let size = (self.inertia[0][0] + self.inertia[1][1] + self.inertia[2][2]) / 3.0;
        solve3(&self.inertia, v, 1.0e-9 * size * size * size).unwrap_or([0.0; 3])
    }
}

fn columns(m: &M3) -> Mat3 {
    Mat3 {
        cx: narrow([m[0][0], m[1][0], m[2][0]]),
        cy: narrow([m[0][1], m[1][1], m[2][1]]),
        cz: narrow([m[0][2], m[1][2], m[2][2]]),
    }
}

impl NodeBeamFrame {
    fn moments(&self) -> Moments {
        let (mass, center) = self.mass_center();
        let mut inertia = [[0.0; 3]; 3];
        let mut momentum = [0.0; 3];
        let mut angular_momentum = [0.0; 3];
        for ((position, velocity), node_mass) in self.positions.iter().zip(&self.velocities).zip(&self.masses)
        {
            let m = f64::from(*node_mass);
            let arm = sub(wide(*position), center);
            let v = wide(*velocity);
            momentum = add_scaled(momentum, m, v);
            angular_momentum = add_scaled(angular_momentum, m, cross(arm, v));
            let square = dot(arm, arm);
            for r in 0..3 {
                inertia[r][r] += m * square;
                for c in 0..3 {
                    inertia[r][c] -= m * arm[r] * arm[c];
                }
            }
        }
        Moments {
            mass,
            center,
            inertia,
            momentum,
            angular_momentum,
        }
    }

    fn anchor_wide(&self) -> V3 {
        [
            f64::from(self.anchor[0]),
            f64::from(self.anchor[1]),
            f64::from(self.anchor[2]),
        ]
    }

    /// The rigid motion that best fits the frame now.
    ///
    /// The fit carries exactly the frame's mass, momentum and angular momentum (to rounding), so a
    /// rigid body given these values moves as the frame does on average.
    pub fn rigid_fit(&self) -> RigidFit {
        let moments = self.moments();
        RigidFit {
            mass: moments.mass as f32,
            center: narrow(add(moments.center, self.anchor_wide())),
            linear_velocity: narrow(scale(moments.momentum, 1.0 / moments.mass)),
            angular_velocity: narrow(moments.spin_for(moments.angular_momentum)),
            inertia: columns(&moments.inertia),
            momentum: narrow(moments.momentum),
            angular_momentum: narrow(moments.angular_momentum),
            rotation: self.rotation,
        }
    }

    /// Gives the frame the impulse `impulse` (N·s) at the world point `world_point`, spread over
    /// the nodes as the rigid velocity change a body of the frame's current shape would take.
    ///
    /// The frame's momentum changes by `impulse` and its angular momentum about the center of mass
    /// by `(world_point - center) × impulse`; the frame's shape and internal vibration are left as
    /// they are. Pinned nodes keep still, so a frame with pinned nodes takes less than the whole
    /// impulse. Non-finite values are ignored.
    pub fn apply_rigid_impulse(&mut self, impulse: Vec3, world_point: Vec3) {
        if !(impulse.is_finite() && world_point.is_finite()) {
            return;
        }
        let moments = self.moments();
        let impulse = wide(impulse);
        let arm = sub(sub(wide(world_point), self.anchor_wide()), moments.center);
        let linear = scale(impulse, 1.0 / moments.mass);
        let angular = moments.spin_for(cross(arm, impulse));
        self.add_rigid_velocity(moments.center, linear, angular);
    }

    /// Adds the rigid velocity field with velocity `linear` (m/s) at the center of mass and
    /// angular velocity `angular` (rad/s) to every node that is not pinned. Non-finite values are
    /// ignored.
    pub fn apply_rigid_velocity_change(&mut self, linear: Vec3, angular: Vec3) {
        if !(linear.is_finite() && angular.is_finite()) {
            return;
        }
        let (_, center) = self.mass_center();
        self.add_rigid_velocity(center, wide(linear), wide(angular));
    }

    fn add_rigid_velocity(&mut self, center: V3, linear: V3, angular: V3) {
        for ((position, velocity), pinned) in
            self.positions.iter().zip(&mut self.velocities).zip(&self.pinned)
        {
            if *pinned {
                continue;
            }
            let arm = sub(wide(*position), center);
            *velocity = narrow(add(wide(*velocity), add(linear, cross(angular, arm))));
        }
    }

    /// Brings the saved rotation up to date with the node positions.
    ///
    /// The best rotation `R` maximizes `Σ m (x - c) · R r` over the nodes, with `r` the node's
    /// offset from the center of mass as built. Turning `R` by a small rotation vector `θ` changes
    /// that sum by `θ · τ - ½ θᵀ H θ`, where `B = Σ m (x - c) (R r)ᵀ`, `τ` is twice the vector of
    /// the antisymmetric part of `B` and `H = tr(B) I - ½ (B + Bᵀ)`, so each Newton step turns `R`
    /// by `H⁻¹ τ`. Starting from the last step's rotation, one or two steps reach rounding.
    pub(super) fn update_rotation(&mut self) {
        let (_, center) = self.mass_center();
        let mut fit = [[0.0; 3]; 3];
        for ((position, rest), mass) in self.positions.iter().zip(&self.rest_offsets).zip(&self.masses) {
            let arm = scale(sub(wide(*position), center), f64::from(*mass));
            let rest = wide(*rest);
            for (row, along) in fit.iter_mut().zip(arm) {
                for (cell, built) in row.iter_mut().zip(rest) {
                    *cell += along * built;
                }
            }
        }
        let mut v = wide(self.rotation.v);
        let mut s = f64::from(self.rotation.s);
        for _ in 0..ROTATION_STEPS {
            let rows = rotation_rows(v, s);
            // B = fit * Rᵀ.
            let mut b = [[0.0; 3]; 3];
            for (out, fit_row) in b.iter_mut().zip(&fit) {
                for (cell, row) in out.iter_mut().zip(&rows) {
                    *cell = dot(*fit_row, *row);
                }
            }
            let trace = b[0][0] + b[1][1] + b[2][2];
            let torque = [b[2][1] - b[1][2], b[0][2] - b[2][0], b[1][0] - b[0][1]];
            let mut hessian = [[0.0; 3]; 3];
            for r in 0..3 {
                hessian[r][r] = trace;
                for c in 0..3 {
                    hessian[r][c] -= 0.5 * (b[r][c] + b[c][r]);
                }
            }
            let size = trace.abs();
            let newton = solve3(&hessian, torque, 1.0e-9 * size * size * size);
            let mut turn = match newton {
                Some(turn) if trace > 0.0 && dot(turn, torque) > 0.0 => turn,
                // No usable curvature (a flat or far-off fit): a plain uphill step.
                _ => scale(torque, 1.0 / (size + 1.0e-30)),
            };
            let turn_squared = dot(turn, turn);
            if turn_squared.is_nan() {
                return;
            }
            if turn_squared > 1.0 {
                turn = scale(turn, 1.0 / sqrt64(turn_squared));
            }
            // q <- q + ½ (θ, 0) q, then back to unit length.
            let new_v = add_scaled(v, 0.5, add(cross(turn, v), scale(turn, s)));
            let new_s = s - 0.5 * dot(turn, v);
            let norm = sqrt64(dot(new_v, new_v) + new_s * new_s);
            if norm.is_nan() || norm <= 0.0 {
                return;
            }
            v = scale(new_v, 1.0 / norm);
            s = new_s / norm;
            if turn_squared < ROTATION_DONE {
                break;
            }
        }
        if v.iter().all(|x| x.is_finite()) && s.is_finite() {
            self.rotation = Quaternion::new(narrow(v), s as f32);
        }
    }
}

/// The rows of the rotation matrix of the unit quaternion `(v, s)`.
fn rotation_rows(v: V3, s: f64) -> M3 {
    let [x, y, z] = v;
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - z * s),
            2.0 * (x * z + y * s),
        ],
        [
            2.0 * (x * y + z * s),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - x * s),
        ],
        [
            2.0 * (x * z - y * s),
            2.0 * (y * z + x * s),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_beam::{BeamMaterial, FrameDef, SolverConfig};

    fn tetra() -> FrameDef {
        let mut def = FrameDef::new();
        let points = [
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, 1.5, 0.0),
            Vec3::new(0.0, 0.0, 2.0),
        ];
        for (index, point) in points.iter().enumerate() {
            def.add_node(*point, 1.0 + index as f32);
        }
        for a in 0..4 {
            for b in a + 1..4 {
                def.add_beam(a, b, &BeamMaterial::STEEL_TUBE).expect("beam");
            }
        }
        def
    }

    #[test]
    fn rotation_rows_match_the_quaternion() {
        let q = Quaternion::new(Vec3::new(0.3, -0.5, 0.2), 0.7).normalize();
        let rows = rotation_rows(wide(q.v), f64::from(q.s));
        let p = Vec3::new(0.4, 1.1, -2.0);
        let turned = q.rotate(p);
        let by_rows = [
            dot(rows[0], wide(p)),
            dot(rows[1], wide(p)),
            dot(rows[2], wide(p)),
        ];
        for (row, turned) in by_rows.into_iter().zip(wide(turned)) {
            assert!((row - turned).abs() < 1.0e-5);
        }
    }

    #[test]
    fn rotation_fit_follows_a_turned_frame() {
        let mut frame = NodeBeamFrame::new(&tetra(), SolverConfig::default()).expect("frame");
        let (_, center) = frame.mass_center();
        // Turn the nodes in steps of about 0.2 rad, as a fast tumble would between steps.
        let step = Quaternion::new(Vec3::new(0.06, -0.05, 0.04), 1.0).normalize();
        let mut total = Quaternion::IDENTITY;
        for _ in 0..40 {
            for position in &mut frame.positions {
                let arm = narrow(sub(wide(*position), center));
                *position = narrow(add(center, wide(step.rotate(arm))));
            }
            frame.update_rotation();
            total = Quaternion::new(
                step.v.scale(total.s) + total.v.scale(step.s) + step.v.cross(total.v),
                step.s * total.s - step.v.dot(total.v),
            )
            .normalize();
            let p = Vec3::new(0.3, -1.0, 0.8);
            let miss = frame.rotation.rotate(p) - total.rotate(p);
            assert!(miss.length_squared() < 1.0e-9, "rotation off by {miss:?}");
        }
    }

    #[test]
    fn rigid_impulse_changes_the_momenta_by_the_impulse() {
        let mut def = tetra();
        def.set_motion(Vec3::new(1.0, 2.0, -1.0), Vec3::new(0.5, -0.2, 0.9), Vec3::ZERO);
        let mut frame = NodeBeamFrame::new(&def, SolverConfig::default()).expect("frame");
        let before = frame.rigid_fit();
        let impulse = Vec3::new(3.0, -4.0, 5.0);
        let point = before.center + Vec3::new(0.2, 0.7, -0.4);
        frame.apply_rigid_impulse(impulse, point);
        let after = frame.rigid_fit();
        let torque = Vec3::new(0.2, 0.7, -0.4).cross(impulse);
        assert!((after.momentum - before.momentum - impulse).length_squared() < 1.0e-9);
        assert!((after.angular_momentum - before.angular_momentum - torque).length_squared() < 1.0e-9);
        let spin = Vec3::new(0.3, 0.1, -0.2);
        frame.apply_rigid_velocity_change(Vec3::new(1.0, 0.0, 0.0), spin);
        let last = frame.rigid_fit();
        assert!((last.linear_velocity - after.linear_velocity - Vec3::X).length_squared() < 1.0e-9);
        assert!((last.angular_velocity - after.angular_velocity - spin).length_squared() < 1.0e-9);
    }
}
