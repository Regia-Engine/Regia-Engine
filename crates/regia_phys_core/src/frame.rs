// SPDX-License-Identifier: MPL-2.0
//! One rendered frame of input, stepped over however many physics steps the frame runs
//! (spec 15 § 1, ADR-14717).
//!
//! A frame that runs several hidden steps must look like one step to gameplay. [`FrameInput`]
//! sorts what gameplay asks for by how it spreads over the frame's steps:
//!
//! * **Forces and torques** are rates: they act on **every** step of the frame, so a force held
//!   through a three-step frame pushes exactly as hard as through three one-step frames. The
//!   world still clears each body's accumulated force after every step; [`World::step_frame`]
//!   re-applies the frame's forces before each one.
//! * **Linear and angular impulses** are one-shot velocity changes: they apply **once**, before the
//!   first step, however many steps follow.
//! * **Teleports** apply once before the first step (before the impulses, so an impulse on a
//!   teleported body uses its new orientation). A teleport wakes the body and moves it the way
//!   [`World::set_transform`] does.
//!
//! A frame that runs no step (`steps` empty) applies nothing and keeps its impulses and teleports
//! in the input for the next frame that steps, so a one-shot intent is never lost to a short
//! frame. Its forces are cleared: a force acts over the frame's time, and that frame had none.
//! After a frame that steps, the whole input is cleared; its buffers keep their capacity, so a
//! caller that reuses one [`FrameInput`] allocates nothing per frame or per step.
//!
//! Entries apply in the order they were added. Strict-mode callers add them in a deterministic
//! order (entity-id order); two forces on one body sum in that order.

use crate::body::BodyType;
use crate::det_math::Mode;
use crate::island::AWAKE_SET;
use crate::linalg::{Transform, Vec3};
use crate::world::{BodyId, World};

/// A force applied at a world-space point on every step of the frame.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PointForce {
    body: BodyId,
    force: Vec3,
    world_point: Vec3,
}

/// Gameplay's input for one frame, consumed by [`World::step_frame`]. See the module docs for how
/// each kind of entry spreads over the frame's steps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrameInput {
    forces: Vec<PointForce>,
    torques: Vec<(BodyId, Vec3)>,
    linear_impulses: Vec<(BodyId, Vec3)>,
    angular_impulses: Vec<(BodyId, Vec3)>,
    teleports: Vec<(BodyId, Transform)>,
}

impl FrameInput {
    /// An empty input.
    pub fn new() -> Self {
        Self::default()
    }

    /// A world-space force (N) at a world-space point, applied on every step of the frame.
    pub fn add_force(&mut self, body: BodyId, force: Vec3, world_point: Vec3) {
        self.forces.push(PointForce {
            body,
            force,
            world_point,
        });
    }

    /// A world-space torque (N·m), applied on every step of the frame.
    pub fn add_torque(&mut self, body: BodyId, torque: Vec3) {
        self.torques.push((body, torque));
    }

    /// A linear impulse (kg·m/s) at the center of mass, applied once before the frame's first step.
    pub fn add_linear_impulse(&mut self, body: BodyId, impulse: Vec3) {
        self.linear_impulses.push((body, impulse));
    }

    /// A world-space angular impulse (kg·m²/s), applied once before the frame's first step.
    pub fn add_angular_impulse(&mut self, body: BodyId, impulse: Vec3) {
        self.angular_impulses.push((body, impulse));
    }

    /// Moves `body` to `transform` once before the frame's first step, waking it.
    pub fn teleport(&mut self, body: BodyId, transform: Transform) {
        self.teleports.push((body, transform));
    }

    /// Whether the input holds no entry.
    pub fn is_empty(&self) -> bool {
        self.forces.is_empty() && self.torques.is_empty() && !self.has_one_shots()
    }

    /// Whether impulses or teleports are waiting for a frame that steps.
    pub fn has_one_shots(&self) -> bool {
        !(self.linear_impulses.is_empty() && self.angular_impulses.is_empty() && self.teleports.is_empty())
    }

    /// Drops every entry, keeping the buffers' capacity.
    pub fn clear(&mut self) {
        self.clear_rates();
        self.linear_impulses.clear();
        self.angular_impulses.clear();
        self.teleports.clear();
    }

    /// Drops the forces and torques, keeping the one-shot entries.
    fn clear_rates(&mut self) {
        self.forces.clear();
        self.torques.clear();
    }
}

impl World {
    /// Advance the world through one frame of `steps` (each a step length in seconds, run in
    /// order with [`World::step`]'s math), applying `frame` as the module docs describe: teleports
    /// then impulses once before the first step, forces and torques before every step.
    ///
    /// With `steps` empty nothing runs and the frame's impulses and teleports stay in `frame` for
    /// the next call that steps; otherwise `frame` is cleared. An empty `frame` with one step is
    /// [`World::step`] exactly.
    ///
    /// A [`Mode::Strict`] world must step equal lengths (`StepPolicy::Fixed` in the app's fixed
    /// loop): lengths that follow the frame rate differ between machines, so their results do too.
    /// Debug builds assert it.
    pub fn step_frame(&mut self, frame: &mut FrameInput, steps: &[f32]) {
        let _span = tracing::trace_span!("phys_core.step_frame", steps = steps.len()).entered();
        debug_assert!(
            self.def.mode != Mode::Strict || steps.windows(2).all(|w| w[0].to_bits() == w[1].to_bits()),
            "a Strict world steps equal lengths; uneven steps belong to Fast mode"
        );
        if steps.is_empty() {
            frame.clear_rates();
            return;
        }
        for &(id, transform) in &frame.teleports {
            if self.is_alive(id) {
                self.wake_body(id);
                self.set_transform(id, transform);
            }
        }
        for &(id, impulse) in &frame.linear_impulses {
            if self.is_alive(id) {
                self.apply_linear_impulse(id, impulse);
            }
        }
        for &(id, impulse) in &frame.angular_impulses {
            if self.is_alive(id) {
                self.apply_angular_impulse(id, impulse);
            }
        }
        for &dt in steps {
            for f in &frame.forces {
                if self.is_alive(f.body) {
                    self.apply_force(f.body, f.force, f.world_point, true);
                }
            }
            for &(id, torque) in &frame.torques {
                if self.is_alive(id) {
                    self.apply_torque(id, torque, true);
                }
            }
            self.step(dt);
        }
        frame.clear();
    }

    /// Apply a world-space torque (N·m) to a dynamic body until the end of the next step
    /// (Box3D's `b3Body_ApplyTorque`); `wake` wakes a sleeping body first.
    pub fn apply_torque(&mut self, id: BodyId, torque: Vec3, wake: bool) {
        if !torque.is_finite() || !self.is_alive(id) || self.body_type(id) != BodyType::Dynamic {
            return;
        }
        if wake && !self.is_awake(id) {
            self.wake_body(id);
        }
        if self.bodies[id.index()].set_index == AWAKE_SET {
            self.solver_scratch.no_applied_force = false;
            self.bodies[id.index()].torque += torque;
        }
    }

    /// Apply a world-space angular impulse (kg·m²/s) to a dynamic body, waking it if non-zero
    /// (Box3D's `b3Body_ApplyAngularImpulse`).
    pub fn apply_angular_impulse(&mut self, id: BodyId, impulse: Vec3) {
        if !impulse.is_finite() || !self.is_alive(id) || self.body_type(id) != BodyType::Dynamic {
            return;
        }
        if impulse.length_squared() > 0.0 {
            self.wake_body(id);
        }
        let b = &mut self.bodies[id.index()];
        if b.set_index == AWAKE_SET {
            b.angular_velocity += b.inv_inertia_world.mul_v(impulse);
        }
    }
}
