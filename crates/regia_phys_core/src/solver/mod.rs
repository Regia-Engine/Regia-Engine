// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/solver.c, src/solver.h and src/core.c (b3MakeSoft), MIT licence.
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Portions ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Body/MotionProperties.inl (per-axis linear and angular motion-lock velocity masking), MIT licence.
//
// MIT License
//
// Copyright (c) 2026 Erin Catto
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//! The Soft Step solver: substepped soft contacts with relaxation and restitution.
//!
//! One step runs, on the awake bodies:
//!
//! 1. prepare every touching contact (overflow color first, then colors in index order);
//! 2. per substep: integrate velocities, warm start, push (soft contacts with position bias), integrate
//!    positions, relax (rigid contacts without bias, then friction);
//! 3. restitution, store the impulses for the next step's warm start, finalize the bodies.
//!
//! [`crate::Mode::Strict`] runs the scalar reference solver: every color serially in that fixed order,
//! one thread and one order on every target. [`crate::Mode::Fast`] runs colored contacts
//! (`0..OVERFLOW_INDEX`) through the canonical wide kernel ([`wide`], hardware SIMD lanes and worker
//! threads) with overflow contacts serial on the scalar overflow solver, when the world fits the wide
//! path; otherwise Fast also runs the scalar reference solver.

pub(crate) mod contact;
pub mod schedule;
pub(crate) mod sync_buf;
pub mod tasks;
pub mod wide;

use crate::body::{Body, NULL};
use crate::constants::{
    GYROSCOPIC_ITERATIONS, MAX_ROTATION, OVERFLOW_INDEX, PI, RELAX_ITERATIONS, SOLVER_ITERATIONS,
};
use crate::det_math::{DetMath, Mode};
use crate::float::{det_max, det_min};
use crate::island::AWAKE_SET;
use crate::joint::{JointBody, JointContext, JointSet};
use crate::linalg::sqrt;
use crate::linalg::{Mat3, Quaternion, Vec3, mul_add};
use crate::world::World;
use tasks::TaskExecutor;

/// Soft constraint coefficients (Box3D's `b3Softness`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Softness {
    /// Position error to velocity bias, per second.
    pub bias_rate: f32,
    /// Scales the effective mass applied to the velocity error.
    pub mass_scale: f32,
    /// Scales the accumulated impulse fed back into the solve.
    pub impulse_scale: f32,
}

/// Box3D's `b3MakeSoft`: a spring of `hertz` and damping ratio `zeta` integrated implicitly over the
/// substep `h`. Zero `hertz` gives all-zero coefficients.
pub fn make_soft(hertz: f32, zeta: f32, h: f32) -> Softness {
    if hertz == 0.0 {
        return Softness {
            bias_rate: 0.0,
            mass_scale: 0.0,
            impulse_scale: 0.0,
        };
    }
    let omega = 2.0 * PI * hertz;
    let a1 = 2.0 * zeta + h * omega;
    let a2 = h * omega * a1;
    let a3 = 1.0 / (1.0 + a2);
    Softness {
        bias_rate: omega / a1,
        mass_scale: a2 * a3,
        impulse_scale: a3,
    }
}

/// Bit set in [`BodyState::flags`] when the body is dynamic (the solver may write its velocities).
pub(crate) const BODY_STATE_DYNAMIC: u32 = 1;

/// A body's solver state for one step (Box3D's `b3BodyState`, 64 bytes / one cache line).
///
/// The 64-byte alignment eliminates false sharing between bodies solved concurrently in one graph
/// color, and the 4-float padding lets wide gather/scatter transpose 4 or 8 bodies directly without
/// touching `flags` (at offset 44).
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BodyState {
    pub v: Vec3,
    pub pad0: f32,
    pub w: Vec3,
    pub pad1: f32,
    /// Position change since the step started.
    pub dp: Vec3,
    /// Solver flags (`BODY_STATE_DYNAMIC` for dynamic bodies; static/kinematic bodies carry 0).
    pub flags: u32,
    /// Rotation change since the step started.
    pub dq: Quaternion,
}

const _: () = {
    assert!(core::mem::size_of::<BodyState>() == 64);
    assert!(core::mem::align_of::<BodyState>() == 64);
    assert!(core::mem::offset_of!(BodyState, v) == 0);
    assert!(core::mem::offset_of!(BodyState, w) == 16);
    assert!(core::mem::offset_of!(BodyState, dp) == 32);
    assert!(core::mem::offset_of!(BodyState, flags) == 44);
    assert!(core::mem::offset_of!(BodyState, dq) == 48);
};

impl BodyState {
    pub const IDENTITY: Self = Self {
        v: Vec3::ZERO,
        pad0: 0.0,
        w: Vec3::ZERO,
        pad1: 0.0,
        dp: Vec3::ZERO,
        flags: 0,
        dq: Quaternion::IDENTITY,
    };
}

/// The step's constants (Box3D's `b3StepContext`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct StepContext {
    pub dt: f32,
    pub inv_dt: f32,
    pub h: f32,
    pub inv_h: f32,
    pub substeps: usize,
    pub gravity: Vec3,
    pub contact_softness: Softness,
    pub static_softness: Softness,
    pub restitution_threshold: f32,
    pub restitution_iterations: usize,
    pub contact_speed: f32,
    pub max_linear_speed: f32,
    pub enable_warm_starting: bool,
}

impl StepContext {
    pub fn new(world: &World, dt: f32) -> Self {
        Self::with_substeps(world, dt, world.def.substeps.max(1))
    }

    fn with_substeps(world: &World, dt: f32, substeps: usize) -> Self {
        let def = &world.def;
        let inv_dt = if dt > 0.0 { 1.0 / dt } else { 0.0 };
        let h = dt / substeps as f32;
        let inv_h = substeps as f32 * inv_dt;
        // The settings clamp (ADR-14778): stiffness within an eighth of the substep rate, damping and
        // push-out speed not negative, NaN as 0. Every in-range setting keeps its bits. The rate is
        // this context's own `inv_h`, so a priority context with multiplied substeps clamps at its
        // finer rate; at the world's substep count this equals `WorldDef::effective_contact_hertz`.
        let contact_hertz = if def.contact_hertz > 0.0 {
            det_min(
                def.contact_hertz,
                crate::world::CONTACT_HERTZ_PER_SUBSTEP_RATE * inv_h,
            )
        } else {
            0.0
        };
        let damping = det_max(def.contact_damping_ratio, 0.0);
        Self {
            dt,
            inv_dt,
            h,
            inv_h,
            substeps,
            gravity: def.gravity,
            contact_softness: make_soft(contact_hertz, damping, h),
            static_softness: make_soft(2.0 * contact_hertz, 0.5 * damping, h),
            restitution_threshold: def.restitution_threshold,
            restitution_iterations: def.restitution_iterations,
            contact_speed: det_max(def.contact_speed, 0.0),
            max_linear_speed: def.max_linear_speed,
            enable_warm_starting: def.enable_warm_starting,
        }
    }
}

/// Box3D's `b3IntegrateVelocitiesTask`: gravity, forces and damping, then the implicit gyroscopic
/// torque in body axes, for the awake-body slice starting at `start`.
pub(crate) fn integrate_velocities_range(
    bodies: &[Body],
    awake_bodies: &[i32],
    states: &mut [BodyState],
    start: usize,
    ctx: &StepContext,
) {
    let h = ctx.h;
    let len = states.len();
    for (state, &body_id) in states.iter_mut().zip(awake_bodies[start..start + len].iter()) {
        let b = &bodies[body_id as usize];
        // Temporary kinematic ragdoll parts retain mass for restoration, but their velocity targets
        // must bypass damping and gyroscopic torque just as they bypass forces and gravity.
        if !b.is_dynamic() && b.mass > 0.0 {
            continue;
        }
        let linear_damping = 1.0 / (1.0 + h * b.linear_damping);
        let angular_damping = 1.0 / (1.0 + h * b.angular_damping);
        let gravity_scale = if b.inv_mass > 0.0 { b.gravity_scale } else { 0.0 };
        let mut dv = Vec3::blend2(h * b.inv_mass, b.force, h * gravity_scale, ctx.gravity);
        let dw = b.inv_inertia_world.mul_v(b.torque).scale(h);
        if b.motion_locks.any_linear() {
            dv = b.motion_locks.mask_linear(dv);
        }
        state.v = mul_add(dv, linear_damping, state.v);
        state.w = mul_add(dw, angular_damping, state.w);
        if !b.motion_locks.is_empty() {
            state.v = b.motion_locks.mask_linear(state.v);
            state.w = b.motion_locks.mask_angular(state.w);
        }

        if b.gyroscopic {
            let q = state.dq.mul_quat(b.transform.q);
            let omega1 = q.inv_rotate(state.w);
            let mut omega2 = omega1;
            let i = b.inertia;
            let (i00, i01, i02, i11, i12, i22) = (i.cx.x, i.cy.x, i.cz.x, i.cy.y, i.cz.y, i.cz.z);
            for _ in 0..GYROSCOPIC_ITERATIONS {
                let (w1, w2, w3) = (omega2.x, omega2.y, omega2.z);
                let iw1 = i00 * w1 + i01 * w2 + i02 * w3;
                let iw2 = i01 * w1 + i11 * w2 + i12 * w3;
                let iw3 = i02 * w1 + i12 * w2 + i22 * w3;
                let d = omega2 - omega1;
                let rhs = Vec3::new(
                    i00 * d.x + i01 * d.y + i02 * d.z + h * (w2 * iw3 - w3 * iw2),
                    i01 * d.x + i11 * d.y + i12 * d.z + h * (w3 * iw1 - w1 * iw3),
                    i02 * d.x + i12 * d.y + i22 * d.z + h * (w1 * iw2 - w2 * iw1),
                );
                let jacobian = Mat3 {
                    cx: Vec3::new(
                        i00 + h * (w2 * i02 - w3 * i01),
                        i01 + h * (w3 * i00 - w1 * i02 - iw3),
                        i02 + h * (w1 * i01 - w2 * i00 + iw2),
                    ),
                    cy: Vec3::new(
                        i01 + h * (w2 * i12 - w3 * i11 + iw3),
                        i11 + h * (w3 * i01 - w1 * i12),
                        i12 + h * (w1 * i11 - w2 * i01 - iw1),
                    ),
                    cz: Vec3::new(
                        i02 + h * (w2 * i22 - w3 * i12 - iw2),
                        i12 + h * (w3 * i02 - w1 * i22 + iw1),
                        i22 + h * (w1 * i12 - w2 * i02),
                    ),
                };
                omega2 -= jacobian.solve(rhs);
            }
            state.w = q.rotate(omega2);
        }
    }
}

/// Box3D's `b3IntegratePositionsTask`: clamp speeds, then advance the position and rotation deltas,
/// for the awake-body slice starting at `start`.
pub(crate) fn integrate_positions_range(
    bodies: &[Body],
    awake_bodies: &[i32],
    states: &mut [BodyState],
    start: usize,
    ctx: &StepContext,
) {
    let h = ctx.h;
    let max_linear_speed = ctx.max_linear_speed;
    let max_angular_speed = MAX_ROTATION * ctx.inv_dt;
    let len = states.len();
    for (state, &body_id) in states.iter_mut().zip(awake_bodies[start..start + len].iter()) {
        let b = &bodies[body_id as usize];
        let v2 = state.v.length_squared();
        if v2 > max_linear_speed * max_linear_speed {
            state.v = state.v.scale(max_linear_speed / sqrt(v2));
        }
        let w2 = state.w.length_squared();
        if w2 > max_angular_speed * max_angular_speed && !b.allow_fast_rotation {
            state.w = state.w.scale(max_angular_speed / sqrt(w2));
        }
        state.dp = mul_add(state.dp, h, state.v);
        state.dq = state.dq.integrate(state.w.scale(h));
    }
}

/// Velocity integration for the awake bodies at `indices` (one substep-rate batch); each body runs
/// the same per-body kernel as the contiguous range form.
fn integrate_velocities(world: &World, states: &mut [BodyState], indices: &[usize], ctx: &StepContext) {
    let awake = &world.sets[AWAKE_SET as usize].bodies;
    for &index in indices {
        integrate_velocities_range(&world.bodies, awake, &mut states[index..=index], index, ctx);
    }
}

/// Position integration for the awake bodies at `indices` (one substep-rate batch); each body runs
/// the same per-body kernel as the contiguous range form.
fn integrate_positions(world: &World, states: &mut [BodyState], indices: &[usize], ctx: &StepContext) {
    let awake = &world.sets[AWAKE_SET as usize].bodies;
    for &index in indices {
        integrate_positions_range(&world.bodies, awake, &mut states[index..=index], index, ctx);
    }
}

/// Counters from the last solve, for tests and benches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SolveStats {
    /// Touching contacts solved.
    pub constraints: usize,
    /// Of those, contacts in the overflow color.
    pub overflow_constraints: usize,
    /// Awake bodies integrated.
    pub awake_bodies: usize,
}

/// Optional constraint hook solved inside the Soft Step substeps alongside contacts.
pub(crate) trait SubstepConstraintHook {
    /// Prepare constraints once per step before the substep loop.
    fn prepare(&mut self, world: &World, ctx: &StepContext);
    /// Warm-start constraints at the start of each substep after velocity integration.
    fn warm_start(&mut self, world: &World, states: &mut [BodyState]);
    /// Substep-rate update before constraint solving (e.g. substepped drivetrain and brush tire).
    fn pre_solve_substep(&mut self, world: &World, states: &mut [BodyState], ctx: &StepContext);
    /// Solve constraints (`use_bias = true` in the biased solve pass, `false` in the relax pass).
    fn solve(&mut self, world: &World, states: &mut [BodyState], ctx: &StepContext, use_bias: bool);
    /// Substep-rate hook called after the relax pass of each substep (e.g. wheel spin reaction).
    fn post_solve_substep(&mut self, _world: &World, _states: &mut [BodyState], _ctx: &StepContext) {}
}

/// The constraint and velocity part of a step: writes the awake bodies' states into
/// `world.solver_scratch.states` for finalize.
///
/// [`Mode::Strict`] always runs the scalar reference solver (one thread, one order on every target).
/// [`Mode::Fast`] runs the wide solver ([`wide`]) on `executor` when [`crate::ExecConfig`] turns
/// `wide_solver` on and the world fits it (see `wide::dispatch::wide_eligible`), and the scalar
/// reference solver otherwise, so a default Fast step hashes like Strict. Every wide backend and
/// worker count produces the same bits, so the worker count and SIMD width never move a result.
pub(crate) fn solve_contacts(
    world: &mut World,
    ctx: &StepContext,
    math: &dyn DetMath,
    hook: Option<&mut dyn SubstepConstraintHook>,
    executor: &dyn TaskExecutor,
) -> SolveStats {
    // Hit candidates are per step; the wide path records none, so clear them for both paths.
    world.hit_candidates.clear();
    if matches!(world.def.mode, Mode::Fast)
        && world.exec.wide_solver
        && hook.is_none()
        && wide::dispatch::wide_eligible(world)
    {
        return wide::dispatch::solve_fast(world, ctx, executor);
    }
    solve_reference(world, ctx, math, hook)
}

/// The scalar reference solver (Box3D's `b3SolverStep`, single-threaded), optionally running a
/// [`SubstepConstraintHook`] inside each substep.
fn solve_reference(
    world: &mut World,
    ctx: &StepContext,
    math: &dyn DetMath,
    mut hook: Option<&mut dyn SubstepConstraintHook>,
) -> SolveStats {
    let _span = tracing::trace_span!("phys_core.solve").entered();
    let awake_count = world.sets[AWAKE_SET as usize].bodies.len();
    let mut states = core::mem::take(&mut world.solver_scratch.states);
    states.clear();
    states.extend(world.sets[AWAKE_SET as usize].bodies.iter().map(|&id| {
        let b = &world.bodies[id as usize];
        BodyState {
            v: b.linear_velocity,
            pad0: 0.0,
            w: b.angular_velocity,
            pad1: 0.0,
            dp: Vec3::ZERO,
            flags: if b.is_dynamic() { BODY_STATE_DYNAMIC } else { 0 },
            dq: Quaternion::IDENTITY,
        }
    }));

    // Overflow first, then the colors in index order.
    let mut order: Vec<i32> = world.graph.colors[OVERFLOW_INDEX].contacts.clone();
    let overflow_constraints = order.len();
    for color in world.graph.colors.iter().take(OVERFLOW_INDEX) {
        order.extend_from_slice(&color.contacts);
    }
    let joint_order: Vec<i32> = if world.joints.joints.is_empty() {
        Vec::new()
    } else {
        let lists = world.joints.color_lists();
        JointSet::stage_order(&lists)
    };
    let joint_bodies: Vec<JointBody> = if joint_order.is_empty() {
        Vec::new()
    } else {
        world
            .bodies
            .iter()
            .map(|b| JointBody {
                transform: b.transform,
                center: b.center,
                local_center: b.local_center,
                inv_mass: b.inv_mass,
                inv_inertia_world: b.inv_inertia_world,
                state_index: if b.set_index == AWAKE_SET {
                    b.local_index
                } else {
                    NULL
                },
            })
            .collect()
    };
    // Always reset the per-step joint readback so a world whose last joint was destroyed reports
    // no stale threshold events.
    world.joints.begin_step();
    if let Some(h) = hook.as_deref_mut() {
        h.prepare(world, ctx);
    }

    let mut island_priorities = std::mem::take(&mut world.schedule_scratch.island_priorities);
    if world.schedule.banded {
        world.fill_island_priorities(&mut island_priorities);
    }
    let mut multipliers = std::mem::take(&mut world.schedule_scratch.island_multipliers);
    world.fill_island_multipliers(&mut multipliers);
    if hook.is_some() {
        // A substep hook (vehicles) owns constraints on bodies the solver cannot attribute to an
        // island batch, so a hooked step solves every island at the base rate (ADR-14733).
        multipliers.fill(schedule::SubstepMultiplier::One);
    }
    // Batch buffers live in the world's scratch so steady steps reuse their capacity.
    let mut indices = std::mem::take(&mut world.schedule_scratch.batch_bodies);
    let mut contacts_by_band = std::mem::take(&mut world.schedule_scratch.contacts_by_band);
    let mut joints_by_band = std::mem::take(&mut world.schedule_scratch.joints_by_band);
    let body_multiplier = |world: &World, id: i32| {
        let island = world.bodies[id as usize].island_id;
        if island == NULL {
            schedule::SubstepMultiplier::One
        } else {
            multipliers[island as usize]
        }
    };
    let neg_hit_threshold = -world.def.hit_event_threshold;
    let mut constraint_count = 0;
    let capture_substeps = world.capture_wants_substeps();
    for multiplier in [
        schedule::SubstepMultiplier::One,
        schedule::SubstepMultiplier::Two,
        schedule::SubstepMultiplier::Four,
    ] {
        indices.clear();
        indices.extend(
            world.sets[AWAKE_SET as usize]
                .bodies
                .iter()
                .enumerate()
                .filter(|&(_, &id)| body_multiplier(world, id) == multiplier)
                .map(|(i, _)| i),
        );
        // The hook runs inside the base-rate batch, which therefore runs even with no awake world
        // body (the hook's own constraints may still act on its states).
        let hook_batch = hook.is_some() && multiplier == schedule::SubstepMultiplier::One;
        if indices.is_empty() && !hook_batch {
            continue;
        }
        let batch_ctx = if multiplier == schedule::SubstepMultiplier::One {
            *ctx
        } else {
            StepContext::with_substeps(world, ctx.dt, ctx.substeps.saturating_mul(multiplier.factor()))
        };
        let ctx = &batch_ctx;
        let jctx = JointContext {
            h: ctx.h,
            inv_h: ctx.inv_h,
            enable_warm_starting: ctx.enable_warm_starting,
            math,
        };
        // Multi-class islands run each band's overflow before its colors. Single-class
        // islands retain joint-then-contact order even while other islands use bands.
        let band_count = if world.schedule.banded {
            4 * (OVERFLOW_INDEX + 1)
        } else {
            1
        };
        let stage = |priority: u8, color: i32, island: i32| {
            if world.schedule.banded {
                usize::from(priority) * (OVERFLOW_INDEX + 1)
                    + if island == NULL
                        || island_priorities[island as usize].count_ones() <= 1
                        || color as usize == OVERFLOW_INDEX
                    {
                        0
                    } else {
                        color as usize + 1
                    }
            } else {
                0
            }
        };
        contacts_by_band.resize_with(band_count, Vec::new);
        joints_by_band.resize_with(band_count, Vec::new);
        contacts_by_band.iter_mut().for_each(Vec::clear);
        joints_by_band.iter_mut().for_each(Vec::clear);
        {
            let _span = tracing::trace_span!("phys_core.prepare").entered();
            for &id in &order {
                let c = &world.contacts[id as usize];
                // A contact without an island solves at the base rate.
                let island_multiplier = if c.island_id == NULL {
                    schedule::SubstepMultiplier::One
                } else {
                    multipliers[c.island_id as usize]
                };
                if island_multiplier != multiplier {
                    continue;
                }
                let band = stage(
                    world.schedule.contact(c.body_a(), c.body_b()),
                    c.color_index,
                    c.island_id,
                );
                for manifold_index in 0..c.sim.manifold_count {
                    contacts_by_band[band].push(contact::prepare_from(
                        &world.bodies,
                        &world.contacts,
                        &states,
                        id,
                        manifold_index,
                        ctx,
                    ));
                    constraint_count += 1;
                }
            }
            for &id in &joint_order {
                let island = world.joint_islands[id as usize].0;
                if island == NULL || multipliers[island as usize] != multiplier {
                    continue;
                }
                let band = stage(
                    world.schedule.joint(id).priority,
                    world.joints.joints[id as usize]
                        .as_ref()
                        .map_or(NULL, |j| j.color),
                    island,
                );
                joints_by_band[band].push(id);
                constraint_count += 1;
            }
            for joints in &joints_by_band {
                world.joints.prepare_batch(joints, &joint_bodies, &jctx);
            }
        }
        // Hook constraints solve right after the first band's joints, which is the base order
        // (joints, hook, contacts) whenever the world is not banded.
        let mut batch_hook = if hook_batch { hook.as_deref_mut() } else { None };
        // The capture observer sees the base-rate sub-steps: their length is `dt / substeps`, the
        // step's own sub-step length. Islands on a 2x or 4x rate solve in their own later batch.
        let capture_batch = capture_substeps && multiplier == schedule::SubstepMultiplier::One;
        for substep in 0..ctx.substeps {
            integrate_velocities(world, &mut states, &indices, ctx);
            for (joints, contacts) in joints_by_band.iter().zip(&contacts_by_band) {
                world.joints.warm_start(joints, &mut states);
                for c in contacts {
                    contact::warm_start(c, &mut states);
                }
            }
            if let Some(h) = batch_hook.as_deref_mut() {
                h.warm_start(world, &mut states);
                h.pre_solve_substep(world, &mut states, ctx);
            }
            for _ in 0..SOLVER_ITERATIONS {
                for (band, (joints, contacts)) in joints_by_band.iter().zip(&mut contacts_by_band).enumerate()
                {
                    world.joints.solve(joints, &mut states, &jctx, true);
                    if band == 0
                        && let Some(h) = batch_hook.as_deref_mut()
                    {
                        h.solve(world, &mut states, ctx, true);
                    }
                    for c in contacts {
                        contact::push(c, &mut states, ctx);
                    }
                }
            }
            // A multi-point contact against a finite convex static finishes one Gauss-Seidel visit
            // short of the soft target. Visit it again while the coming integrate would still leave a
            // point past LINEAR_SLOP. A half-space, mesh, or height field, a one-point manifold, a
            // spring already capped at contact_speed, and a point already due to enter the slop
            // write nothing.
            for _ in 0..contact::STATIC_SLOP_RECOVERY_PASSES {
                let mut recovered = false;
                for contacts in contacts_by_band.iter_mut() {
                    for c in contacts.iter_mut() {
                        recovered |= contact::recover_static_slop(c, &mut states, ctx);
                    }
                }
                if !recovered {
                    break;
                }
            }
            integrate_positions(world, &mut states, &indices, ctx);
            for _ in 0..RELAX_ITERATIONS {
                for (band, (joints, contacts)) in joints_by_band.iter().zip(&mut contacts_by_band).enumerate()
                {
                    world.joints.solve(joints, &mut states, &jctx, false);
                    if band == 0
                        && let Some(h) = batch_hook.as_deref_mut()
                    {
                        h.solve(world, &mut states, ctx, false);
                    }
                    for c in contacts {
                        contact::relax(c, &mut states, ctx);
                    }
                }
            }
            if let Some(h) = batch_hook.as_deref_mut() {
                h.post_solve_substep(world, &mut states, ctx);
            }
            if capture_batch {
                world.capture_substep(&states, u32::try_from(substep).unwrap_or(u32::MAX), ctx.dt);
            }
        }
        let any_restitution = contacts_by_band.iter().flatten().any(|c| c.restitution > 0.0);
        if ctx.restitution_iterations > 0 && any_restitution {
            for _ in 0..ctx.restitution_iterations {
                for c in contacts_by_band.iter_mut().flatten() {
                    contact::restitution(c, &mut states, ctx);
                }
            }
        }
        for c in contacts_by_band.iter().flatten() {
            if contact::store(c, &mut world.contacts, neg_hit_threshold) {
                world.hit_candidates.push(c.contact_id);
            }
        }
    }
    if !joint_order.is_empty() {
        world.joints.finish_step();
    }
    world.schedule_scratch.island_priorities = island_priorities;
    world.schedule_scratch.island_multipliers = multipliers;
    world.schedule_scratch.batch_bodies = indices;
    world.schedule_scratch.contacts_by_band = contacts_by_band;
    world.schedule_scratch.joints_by_band = joints_by_band;
    let stats = SolveStats {
        constraints: constraint_count,
        overflow_constraints,
        awake_bodies: awake_count,
    };
    world.solver_scratch.states = states;
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_coefficients_match_hand_values() {
        // hertz 30, zeta 10, h = 1/240: omega = 60 pi, a1 = 20 + omega h, a2 = omega h a1.
        let h = 1.0 / 240.0;
        let s = make_soft(30.0, 10.0, h);
        let omega = 2.0 * PI * 30.0;
        let a1 = 20.0 + h * omega;
        let a2 = h * omega * a1;
        assert_eq!(s.bias_rate, omega / a1);
        assert_eq!(s.mass_scale, a2 / (1.0 + a2));
        assert_eq!(s.impulse_scale, 1.0 / (1.0 + a2));
        // Hand-computed in f64: omega = 188.49556, a1 = 20.785398, a2 = 16.324793, bias 9.0686528,
        // mass 0.94227932, impulse 0.05772068.
        assert!((s.bias_rate - 9.068_653).abs() < 1e-4);
        assert!((s.mass_scale - 0.942_279_3).abs() < 1e-6);
        assert!((s.impulse_scale - 0.057_720_68).abs() < 1e-6);
        assert!((s.mass_scale + s.impulse_scale - 1.0).abs() < 1e-6);
    }

    #[test]
    fn zero_hertz_is_all_zero() {
        let s = make_soft(0.0, 10.0, 0.01);
        assert_eq!(s, Softness::default());
    }

    /// Counts hook calls and records the substep counts it sees; adds no constraint rows.
    #[derive(Default)]
    struct CountingHook {
        prepares: usize,
        base_substeps: usize,
        warm_starts: usize,
        pre_solves: usize,
        solves: usize,
        post_solves: usize,
        max_substeps_seen: usize,
    }

    impl SubstepConstraintHook for CountingHook {
        fn prepare(&mut self, _world: &World, ctx: &StepContext) {
            self.prepares += 1;
            self.base_substeps = ctx.substeps;
        }
        fn warm_start(&mut self, _world: &World, _states: &mut [BodyState]) {
            self.warm_starts += 1;
        }
        fn pre_solve_substep(&mut self, _world: &World, _states: &mut [BodyState], ctx: &StepContext) {
            self.pre_solves += 1;
            self.max_substeps_seen = self.max_substeps_seen.max(ctx.substeps);
        }
        fn solve(&mut self, _world: &World, _states: &mut [BodyState], ctx: &StepContext, _use_bias: bool) {
            self.solves += 1;
            self.max_substeps_seen = self.max_substeps_seen.max(ctx.substeps);
        }
        fn post_solve_substep(&mut self, _world: &World, _states: &mut [BodyState], _ctx: &StepContext) {
            self.post_solves += 1;
        }
    }

    fn box_stack(request: Option<schedule::SubstepMultiplier>) -> (World, Vec<crate::BodyId>) {
        use crate::narrow::hull::Hull;
        use crate::{BodyDef, BodyType, Shape, ShapeDef, WorldDef};
        let mut world = World::new(WorldDef::default());
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
            ))
            .expect("ground");
        let boxes: Vec<_> = (0..3)
            .map(|i| {
                world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(0.0, 0.5 + i as f32 * 0.999 - 0.001, 0.0),
                        ShapeDef::new(Shape::Hull(Hull::make_cube(0.5))),
                    ))
                    .expect("box")
            })
            .collect();
        if let Some(m) = request {
            world.set_body_substep_multiplier(boxes[2], m).expect("request");
        }
        (world, boxes)
    }

    fn stack_bits(world: &World, ids: &[crate::BodyId]) -> Vec<u32> {
        ids.iter()
            .flat_map(|&id| {
                let p = world.position(id);
                let v = world.linear_velocity(id);
                let w = world.angular_velocity(id);
                [p.x, p.y, p.z, v.x, v.y, v.z, w.x, w.y, w.z].map(f32::to_bits)
            })
            .collect()
    }

    #[test]
    fn hooked_steps_solve_requested_islands_at_the_base_rate() {
        const STEPS: usize = 30;
        let dt = 1.0 / 60.0;
        // Without a hook the 4x request changes the stack's bits, so the comparison below is live.
        let (mut plain, ids) = box_stack(None);
        let (mut requested, _) = box_stack(Some(schedule::SubstepMultiplier::Four));
        for _ in 0..STEPS {
            plain.step(dt);
            requested.step(dt);
        }
        assert_ne!(stack_bits(&plain, &ids), stack_bits(&requested, &ids));

        let (mut plain, ids) = box_stack(None);
        let (mut requested, _) = box_stack(Some(schedule::SubstepMultiplier::Four));
        let mut plain_hook = CountingHook::default();
        let mut requested_hook = CountingHook::default();
        for _ in 0..STEPS {
            plain.step_with_hook(dt, &mut plain_hook);
            requested.step_with_hook(dt, &mut requested_hook);
        }
        assert_eq!(stack_bits(&plain, &ids), stack_bits(&requested, &ids));
        // The request stays saved; only hooked steps ignore it.
        assert_eq!(
            requested.island_substep_multiplier(ids[2]).expect("island"),
            schedule::SubstepMultiplier::Four
        );
        let substeps = requested_hook.base_substeps;
        assert!(substeps > 0);
        assert_eq!(requested_hook.prepares, STEPS);
        assert_eq!(requested_hook.warm_starts, STEPS * substeps);
        assert_eq!(requested_hook.pre_solves, STEPS * substeps);
        assert_eq!(requested_hook.post_solves, STEPS * substeps);
        assert_eq!(
            requested_hook.solves,
            STEPS * substeps * (SOLVER_ITERATIONS + RELAX_ITERATIONS)
        );
        assert_eq!(requested_hook.max_substeps_seen, requested_hook.base_substeps);
    }

    #[test]
    fn hook_runs_every_substep_with_no_awake_body() {
        use crate::{BodyDef, BodyType, Shape, ShapeDef, WorldDef};
        let mut world = World::new(WorldDef::default());
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
            ))
            .expect("ground");
        let mut hook = CountingHook::default();
        world.step_with_hook(1.0 / 60.0, &mut hook);
        let substeps = hook.base_substeps;
        assert!(substeps > 0);
        assert_eq!(hook.prepares, 1);
        assert_eq!(hook.pre_solves, substeps);
        assert_eq!(hook.post_solves, substeps);
        assert_eq!(hook.solves, substeps * (SOLVER_ITERATIONS + RELAX_ITERATIONS));
    }
}
