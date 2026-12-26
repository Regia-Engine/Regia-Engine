// SPDX-License-Identifier: MPL-2.0
//! Narrow force, torque, impulse and body-state seam between multirotor flight dynamics and the
//! active physics backend (ADR-15927).
//!
//! Keeping the solver's physics dependency to this three-method trait isolates multirotor flight
//! dynamics from backend internals while the typed physics stack lands its own body API.

use regia_core::math::{Quat, Vec3};

use crate::backend::{BodyOps, ImpulseOutcome};
use crate::components::RigidBodyHandle;
use crate::world::PhysicsWorld;

/// Rigid-body state snapshot read before each multirotor flight step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MultirotorBodyState {
    /// Body translation in world meters.
    pub translation: Vec3,
    /// Body orientation (body local to world).
    pub rotation: Quat,
    /// Center-of-mass linear velocity in world m/s.
    pub linear_velocity: Vec3,
    /// Angular velocity in world rad/s.
    pub angular_velocity: Vec3,
    /// Body mass in kilograms.
    pub mass: f32,
    /// Center of mass in body-local meters.
    pub center_of_mass: Vec3,
    /// Diagonal principal moments of inertia in body-local kg·m².
    pub principal_inertia: Vec3,
}

/// Net world-space force and torque applied to a multirotor body for one fixed step.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MultirotorWrench {
    /// Force in world newtons.
    pub force: Vec3,
    /// Torque about the center of mass in world newton-meters.
    pub torque: Vec3,
}

/// One-shot world-space linear and angular impulse applied to a multirotor body (e.g. a blast or
/// shock wave).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MultirotorImpulse {
    /// Linear impulse in world kg·m/s.
    pub linear: Vec3,
    /// Angular impulse in world kg·m²/s.
    pub angular: Vec3,
}

/// Minimal interface a physics backend provides to [`crate::multirotor::Multirotor`].
///
/// Implementations supply only pose/velocity/inertia readback, per-step force/torque replacement,
/// and one-shot linear/angular impulses.
pub trait MultirotorBodySeam {
    /// Reads the live dynamic state of `handle`, or `None` if the body is missing or not dynamic.
    fn read_body(&self, handle: RigidBodyHandle) -> Option<MultirotorBodyState>;

    /// Replaces the persistent user force and torque on `handle` for the upcoming step.
    /// Returns `false` if the body is missing or not dynamic.
    fn set_wrench(&mut self, handle: RigidBodyHandle, wrench: MultirotorWrench) -> bool;

    /// Applies an immediate world-space linear and angular impulse to `handle`.
    /// Returns `false` if the body is missing or not dynamic.
    fn apply_impulse(&mut self, handle: RigidBodyHandle, impulse: MultirotorImpulse) -> bool;
}

impl MultirotorBodySeam for PhysicsWorld {
    fn read_body(&self, handle: RigidBodyHandle) -> Option<MultirotorBodyState> {
        let state = BodyOps::body_state(self, handle)?;
        if !state.is_dynamic {
            return None;
        }
        let rapier_handle = handle.to_handle();
        let (mass, center_of_mass, principal_inertia) = self
            .entity_of_body(rapier_handle)
            .and_then(|entity| self.body_mass_info(entity))
            .map(|info| (info.mass, info.center_of_mass, info.principal_inertia))
            .or_else(|| {
                #[cfg(all(feature = "phys_v2", not(feature = "rapier")))]
                {
                    self.bodies.with_untracked(|store| {
                        let rb = store.set.get(rapier_handle)?;
                        let local = &rb.mass_properties().local_mprops;
                        Some((
                            rb.mass(),
                            crate::convert::from_rapier_vec3(rb.local_center_of_mass()),
                            crate::convert::from_rapier_vec3(local.principal_inertia()),
                        ))
                    })
                }
                #[cfg(any(not(feature = "phys_v2"), feature = "rapier"))]
                {
                    let rb = self.bodies.get(rapier_handle)?;
                    let local = &rb.mass_properties().local_mprops;
                    Some((
                        rb.mass(),
                        crate::convert::from_rapier_vec3(rb.local_center_of_mass()),
                        crate::convert::from_rapier_vec3(local.principal_inertia()),
                    ))
                }
            })?;
        if !(mass.is_finite() && mass > 0.0) {
            return None;
        }
        Some(MultirotorBodyState {
            translation: state.translation,
            rotation: state.rotation,
            linear_velocity: state.linear,
            angular_velocity: state.angular,
            mass,
            center_of_mass,
            principal_inertia,
        })
    }

    fn set_wrench(&mut self, handle: RigidBodyHandle, wrench: MultirotorWrench) -> bool {
        if !BodyOps::body_is_dynamic(self, handle) {
            return false;
        }
        let force = if wrench.force.is_finite() {
            wrench.force
        } else {
            Vec3::ZERO
        };
        let torque = if wrench.torque.is_finite() {
            wrench.torque
        } else {
            Vec3::ZERO
        };
        BodyOps::set_body_force(self, handle, force, torque);
        true
    }

    fn apply_impulse(&mut self, handle: RigidBodyHandle, impulse: MultirotorImpulse) -> bool {
        if !(impulse.linear.is_finite() && impulse.angular.is_finite()) {
            return false;
        }
        BodyOps::apply_body_impulse(self, handle, impulse.linear, impulse.angular) == ImpulseOutcome::Applied
    }
}
