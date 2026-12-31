// SPDX-License-Identifier: MPL-2.0
//! Bridge between hover controllers and [`crate::seam::Seam`] (ADR-15574): converts orthonormal
//! [`Basis3`] frames to solver [`Quaternion`]s and drives the controllers of any hover law inside
//! [`crate::seam::Seam::step_with_driver`].

use crate::arena::EntityId;
use crate::hover::{HoverError, HoverIntegratorOn, HoverRules, HoverState, step_hover_on};
use crate::linalg::{Quaternion, Vec3, sqrt};
use crate::seam::{Controller, ControllerDriver, ControllerProposal};
use crate::types::Basis3;

/// Convert a right-handed orthonormal [`Basis3`] (`right`, `up`, `front` as rotation-matrix
/// columns) to a unit [`Quaternion`] using Shepperd's four-branch extraction (S. W. Shepperd,
/// "Quaternion from Rotation Matrix", *Journal of Guidance and Control* 1(3), 1978, pp. 223–224).
///
/// Uses only IEEE `+ - * /` and [`sqrt`], selects the largest diagonal branch for numerical
/// stability, canonicalizes `s >= 0.0`, and normalizes. Non-finite or degenerate bases return
/// [`Quaternion::IDENTITY`].
#[must_use]
pub fn basis_to_quaternion(b: &Basis3) -> Quaternion {
    let m00 = b.right.x;
    let m10 = b.right.y;
    let m20 = b.right.z;
    let m01 = b.up.x;
    let m11 = b.up.y;
    let m21 = b.up.z;
    let m02 = b.front.x;
    let m12 = b.front.y;
    let m22 = b.front.z;
    if !(m00.is_finite()
        && m10.is_finite()
        && m20.is_finite()
        && m01.is_finite()
        && m11.is_finite()
        && m21.is_finite()
        && m02.is_finite()
        && m12.is_finite()
        && m22.is_finite())
    {
        return Quaternion::IDENTITY;
    }

    let trace = m00 + m11 + m22;
    let (x, y, z, w) = if trace > 0.0 {
        let s = 2.0 * sqrt(trace + 1.0);
        if !(s.is_finite() && s > 1e-6) {
            return Quaternion::IDENTITY;
        }
        ((m21 - m12) / s, (m02 - m20) / s, (m10 - m01) / s, 0.25 * s)
    } else if m00 >= m11 && m00 >= m22 {
        let d = 1.0 + m00 - m11 - m22;
        let s = if d > 0.0 { 2.0 * sqrt(d) } else { 0.0 };
        if !(s.is_finite() && s > 1e-6) {
            return Quaternion::IDENTITY;
        }
        (0.25 * s, (m01 + m10) / s, (m02 + m20) / s, (m21 - m12) / s)
    } else if m11 >= m22 {
        let d = 1.0 + m11 - m00 - m22;
        let s = if d > 0.0 { 2.0 * sqrt(d) } else { 0.0 };
        if !(s.is_finite() && s > 1e-6) {
            return Quaternion::IDENTITY;
        }
        ((m01 + m10) / s, 0.25 * s, (m12 + m21) / s, (m02 - m20) / s)
    } else {
        let d = 1.0 + m22 - m00 - m11;
        let s = if d > 0.0 { 2.0 * sqrt(d) } else { 0.0 };
        if !(s.is_finite() && s > 1e-6) {
            return Quaternion::IDENTITY;
        }
        ((m02 + m20) / s, (m12 + m21) / s, 0.25 * s, (m10 - m01) / s)
    };

    let q = if w < 0.0 {
        Quaternion::new(Vec3::new(-x, -y, -z), -w)
    } else {
        Quaternion::new(Vec3::new(x, y, z), w)
    };
    q.normalize()
}

/// Pose and velocity access a hover state gives [`HoverSeamDriver`].
///
/// The seam's contact pipeline works on a world position, a unit [`Quaternion`] and a world
/// velocity. A state with another attitude representation converts it in
/// [`Self::seam_rotation`]; contacts never write the attitude back.
pub trait HoverSeamBody {
    /// World position of the body origin, metres.
    fn seam_position(&self) -> Vec3;
    /// World rotation as a unit quaternion.
    fn seam_rotation(&self) -> Quaternion;
    /// World velocity, metres per second.
    fn seam_velocity(&self) -> Vec3;
    /// Store a contact-resolved position.
    fn set_seam_position(&mut self, position: Vec3);
    /// Store a velocity changed by a push reaction or a contact.
    fn set_seam_velocity(&mut self, velocity: Vec3);
}

impl HoverSeamBody for HoverState {
    fn seam_position(&self) -> Vec3 {
        self.pose.position
    }
    fn seam_rotation(&self) -> Quaternion {
        basis_to_quaternion(&self.pose.rotation)
    }
    fn seam_velocity(&self) -> Vec3 {
        self.velocity
    }
    fn set_seam_position(&mut self, position: Vec3) {
        self.pose.position = position;
    }
    fn set_seam_velocity(&mut self, velocity: Vec3) {
        self.velocity = velocity;
    }
}

/// [`HoverSeamDriver`] over [`HoverState`], the axis-spring law.
pub type AxisHoverSeamDriver<'a, G> = HoverSeamDriver<'a, HoverState, G>;

/// [`ControllerDriver`] that steps hover controllers of any law `S` over ground `G` inside
/// [`crate::seam::Seam::step_with_driver`] (ADR-15574).
///
/// For each seam controller whose [`EntityId`] matches an entry in `states`:
/// 1. Adds the previous tick's Push reaction (`reaction_dv`) to the state's velocity when non-zero;
/// 2. Steps [`step_hover_on`] with the matching input (or the input type's default when omitted);
/// 3. Proposes the new pose and velocity to the seam's contact pipeline;
/// 4. Writes any contact-resolved position/velocity change back into the state in
///    [`ControllerDriver::after_controller_contacts`].
pub struct HoverSeamDriver<'a, S: HoverIntegratorOn<G>, G: ?Sized> {
    states: &'a mut [(EntityId, S)],
    inputs: &'a [(EntityId, S::Input)],
    ground: &'a G,
    params: &'a S::Params,
    rules: HoverRules,
    proposed: Vec<(EntityId, Vec3, Vec3)>,
    outcomes: Vec<(EntityId, Result<S::Report, HoverError>)>,
}

impl<'a, S: HoverIntegratorOn<G>, G: ?Sized> HoverSeamDriver<'a, S, G> {
    /// Create a driver for one tick over `states`, `inputs`, `ground` and `params`, running the
    /// law of `S`.
    #[must_use]
    pub fn new(
        states: &'a mut [(EntityId, S)],
        inputs: &'a [(EntityId, S::Input)],
        ground: &'a G,
        params: &'a S::Params,
    ) -> Self {
        let cap = states.len();
        Self {
            states,
            inputs,
            ground,
            params,
            rules: S::RULES,
            proposed: Vec::with_capacity(cap),
            outcomes: Vec::with_capacity(cap),
        }
    }

    /// Require the law the host saved with its session. A law other than the one of `S` makes
    /// every step report [`HoverError::LawMismatch`] and leaves the states unstepped.
    #[must_use]
    pub fn with_rules(mut self, rules: HoverRules) -> Self {
        self.rules = rules;
        self
    }

    /// Outcomes returned by [`step_hover_on`] during this tick, in controller step order.
    #[must_use]
    pub fn outcomes(&self) -> &[(EntityId, Result<S::Report, HoverError>)] {
        &self.outcomes
    }
}

impl<S, G> ControllerDriver for HoverSeamDriver<'_, S, G>
where
    S: HoverIntegratorOn<G> + HoverSeamBody,
    S::Input: Default,
    G: ?Sized,
{
    fn drive_controller(
        &mut self,
        controller: &Controller,
        reaction_dv: Vec3,
        _dt: f32,
    ) -> Option<ControllerProposal> {
        let entity = controller.entity();
        let (_, state) = self.states.iter_mut().find(|(id, _)| *id == entity)?;
        let idle = S::Input::default();
        let input = self
            .inputs
            .iter()
            .find(|(id, _)| *id == entity)
            .map_or(&idle, |(_, input)| input);
        if reaction_dv != Vec3::ZERO {
            state.set_seam_velocity(state.seam_velocity() + reaction_dv);
        }
        let outcome = step_hover_on(state, input, self.ground, self.params, self.rules);
        self.outcomes.push((entity, outcome));
        let position = state.seam_position();
        let velocity = state.seam_velocity();
        self.proposed.push((entity, position, velocity));
        Some(ControllerProposal {
            position,
            rotation: state.seam_rotation(),
            velocity,
        })
    }

    fn after_controller_contacts(
        &mut self,
        controller: &Controller,
        resolved_position: Vec3,
        resolved_velocity: Vec3,
    ) {
        let entity = controller.entity();
        let Some((_, prop_pos, prop_vel)) = self.proposed.iter().find(|(id, _, _)| *id == entity) else {
            return;
        };
        let pos_changed =
            resolved_position.to_array().map(f32::to_bits) != prop_pos.to_array().map(f32::to_bits);
        let vel_changed =
            resolved_velocity.to_array().map(f32::to_bits) != prop_vel.to_array().map(f32::to_bits);
        if !(pos_changed || vel_changed) {
            return;
        }
        if let Some((_, state)) = self.states.iter_mut().find(|(id, _)| *id == entity) {
            if pos_changed {
                state.set_seam_position(resolved_position);
            }
            if vel_changed {
                state.set_seam_velocity(resolved_velocity);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::basis_to_quaternion;
    use crate::PinnedLibm;
    use crate::collide::shape::basis_from_mat3;
    use crate::linalg::{Quaternion, Vec3};
    use crate::types::Basis3;

    #[test]
    fn basis_to_quaternion_roundtrips_all_four_shepperd_branches() {
        let axes = [
            (Vec3::Y, 0.0),
            (Vec3::Y, 0.7),
            (Vec3::X, 3.0),
            (Vec3::Y, 3.05),
            (Vec3::Z, 3.1),
            (Vec3::new(1.0, 2.0, -1.5).normalize(), 2.3),
        ];
        for (axis, angle) in axes {
            let q = Quaternion::from_axis_angle(axis, angle, &PinnedLibm).normalize();
            let basis = basis_from_mat3(q.to_matrix());
            let back = basis_to_quaternion(&basis);
            let dot = q.dot(back).abs();
            assert!(dot > 1.0 - 1e-5, "angle {angle} about {axis:?}: |q.back| = {dot}");
            let m0 = q.to_matrix();
            let m1 = back.to_matrix();
            assert!((m0.cx - m1.cx).length() < 1e-5);
            assert!((m0.cy - m1.cy).length() < 1e-5);
            assert!((m0.cz - m1.cz).length() < 1e-5);
        }
        let bad = Basis3 {
            right: Vec3::new(f32::NAN, 0.0, 0.0),
            ..Basis3::IDENTITY
        };
        assert_eq!(basis_to_quaternion(&bad), Quaternion::IDENTITY);
    }
}
