// SPDX-License-Identifier: MPL-2.0
//! Saving and restoring a flying [`Aircraft`] (ADR-16843), for rollback and rewinding.
//!
//! An [`AircraftSnapshot`] holds the body's pose and velocities, the forces waiting on it, the
//! aircraft's counters and readouts, and the optional effects' memory (past downwash and the
//! separation flags). The outer shape is not in it, only a check that it is the same one. An airborne
//! aircraft goes on from it with the same bits. A wheel on the ground also has solver memory in the
//! physics world, which a snapshot of one aircraft does not hold.
//!
//! It is an in-memory value for the same configuration, not a file format.

use regia_core::math::{Quat, Vec3};

use super::effects::{EffectReport, EffectState};
use super::fluid::FluidBodyState;
use super::shell::ShellLoads;
use super::shell_body::ShellAir;
use super::{AeroError, Aircraft, AircraftInput, GearState, Loads, SurfaceState};
use crate::convert::{from_rapier_pose, from_rapier_vec3, to_rapier_pose, to_rapier_vec3};
use crate::vehicle::checked_pose;
use crate::world::PhysicsWorld;

/// One aircraft's state between two fixed steps. See the [module docs](self).
#[derive(Debug, Clone, PartialEq)]
pub struct AircraftSnapshot {
    /// Body origin, world meters.
    pub translation: Vec3,
    /// Body rotation.
    pub rotation: Quat,
    /// Velocity of the center of mass, m/s.
    pub linear_velocity: Vec3,
    /// Angular velocity, world rad/s.
    pub angular_velocity: Vec3,
    /// The effects' memory.
    pub effects: EffectState,
    /// The input of the last step.
    pub input: AircraftInput,
    /// Fixed steps applied.
    pub steps: u64,
    user_force: Vec3,
    user_torque: Vec3,
    applied_force: Vec3,
    applied_torque: Vec3,
    surfaces: Vec<SurfaceState>,
    thrusts: Vec<f32>,
    gear: Vec<GearState>,
    loads: Loads,
    report: EffectReport,
    shell_shape: Option<u64>,
    shell_loads: ShellLoads,
    shell_air: Option<ShellAir>,
    fluid_state: FluidBodyState,
}

impl AircraftSnapshot {
    fn check_fits(&self, plane: &Aircraft) -> Result<(), AeroError> {
        let field = |name: &str| AeroError::InvalidConfig {
            field: format!("snapshot.{name}"),
        };
        if self.surfaces.len() != plane.surfaces.len() {
            return Err(field("surfaces"));
        }
        if self.thrusts.len() != plane.thrusts.len() {
            return Err(field("engines"));
        }
        if self.gear.len() != plane.gear.len() {
            return Err(field("gear"));
        }
        if self.shell_shape != shell_shape(plane) {
            return Err(field("shell"));
        }
        if !(self.linear_velocity.is_finite() && self.angular_velocity.is_finite()) {
            return Err(AeroError::InvalidPose);
        }
        checked_pose(self.translation, self.rotation)
            .map(|_| ())
            .map_err(|_| AeroError::InvalidPose)
    }
}

/// The identity of the outer shape an aircraft flies with.
fn shell_shape(plane: &Aircraft) -> Option<u64> {
    plane.shell.as_ref().map(|shell| shell.rest().shape_hash())
}

impl Aircraft {
    /// The aircraft's state, for [`Aircraft::restore`]. Take it between fixed steps.
    ///
    /// # Errors
    /// [`AeroError::ChassisMissing`] when the body is gone.
    pub fn snapshot(&self, physics: &PhysicsWorld) -> Result<AircraftSnapshot, AeroError> {
        let Some(body) = physics.bodies.get(self.chassis.to_handle()) else {
            return Err(AeroError::ChassisMissing);
        };
        let (translation, rotation) = from_rapier_pose(body.position());
        Ok(AircraftSnapshot {
            translation,
            rotation,
            linear_velocity: from_rapier_vec3(body.linvel()),
            angular_velocity: from_rapier_vec3(body.angvel()),
            effects: self.effect_state,
            input: self.input,
            steps: self.steps,
            user_force: from_rapier_vec3(body.user_force()),
            user_torque: from_rapier_vec3(body.user_torque()),
            applied_force: self.applied_force,
            applied_torque: self.applied_torque,
            surfaces: self.surfaces.clone(),
            thrusts: self.thrusts.clone(),
            gear: self.gear.clone(),
            loads: self.loads,
            report: self.effect_report,
            shell_shape: shell_shape(self),
            shell_loads: self.shell_loads,
            shell_air: self.shell_air,
            fluid_state: self.fluid_state,
        })
    }

    /// Puts the aircraft back into `snapshot`, taken from an aircraft with the same parts. Nothing
    /// changes on error.
    ///
    /// # Errors
    /// [`AeroError::InvalidConfig`] when the part counts or the outer shapes differ,
    /// [`AeroError::InvalidPose`] for a pose or velocity that is not finite, [`AeroError::ChassisMissing`] when the body is gone.
    pub fn restore(
        &mut self,
        physics: &mut PhysicsWorld,
        snapshot: &AircraftSnapshot,
    ) -> Result<(), AeroError> {
        snapshot.check_fits(self)?;
        let Some(body) = physics.bodies.get_mut(self.chassis.to_handle()) else {
            return Err(AeroError::ChassisMissing);
        };
        body.set_position(to_rapier_pose(snapshot.translation, snapshot.rotation), true);
        body.set_linvel(to_rapier_vec3(snapshot.linear_velocity), true);
        body.set_angvel(to_rapier_vec3(snapshot.angular_velocity), true);
        body.reset_forces(true);
        body.add_force(to_rapier_vec3(snapshot.user_force), true);
        body.reset_torques(true);
        body.add_torque(to_rapier_vec3(snapshot.user_torque), true);
        self.effect_state = snapshot.effects;
        self.effect_report = snapshot.report;
        self.input = snapshot.input;
        self.steps = snapshot.steps;
        self.applied_force = snapshot.applied_force;
        self.applied_torque = snapshot.applied_torque;
        self.surfaces.clone_from(&snapshot.surfaces);
        self.thrusts.clone_from(&snapshot.thrusts);
        self.gear.clone_from(&snapshot.gear);
        self.loads = snapshot.loads;
        self.shell_loads = snapshot.shell_loads;
        self.shell_air = snapshot.shell_air;
        self.fluid_state = snapshot.fluid_state;
        Ok(())
    }
}
