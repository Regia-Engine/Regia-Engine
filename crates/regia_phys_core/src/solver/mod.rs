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
pub(crate) mod support;
pub(crate) mod sync_buf;
pub mod tasks;
pub mod wide;

use crate::body::{Body, MotionLocks, NULL};
use crate::constants::{
    GYROSCOPIC_ITERATIONS, MAX_ROTATION, OVERFLOW_INDEX, PI, RELAX_ITERATIONS, SOLVER_ITERATIONS,
};
use crate::det_math::{DetMath, Mode};
use crate::float::{det_max, det_min};
use crate::island::AWAKE_SET;
use crate::joint::{JointBody, JointContext};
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

/// Linear speed policy for continuous-collision bullets during one step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BulletSpeed {
    WorldLimit,
    Uncapped,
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
    pub bullet_speed: BulletSpeed,
    pub enable_warm_starting: bool,
}

impl StepContext {
    pub fn new(world: &World, dt: f32, bullet_speed: BulletSpeed) -> Self {
        Self::with_substeps(world, dt, world.def.substeps.max(1), bullet_speed)
    }

    fn with_substeps(world: &World, dt: f32, substeps: usize, bullet_speed: BulletSpeed) -> Self {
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
            bullet_speed,
            enable_warm_starting: def.enable_warm_starting,
        }
    }
}

/// Body inputs shared by all velocity integrations at the same substep size. Only gyroscopic
/// torque needs the body's inertia tensor and the current angular velocity on every substep.
struct VelocityStep {
    dv: Vec3,
    linear_damping: f32,
    dw: Vec3,
    angular_damping: f32,
    locks: MotionLocks,
    gyro_body: i32,
}

impl VelocityStep {
    fn prepare(b: &Body, id: i32, h: f32, gravity: Vec3, external: &[Option<(Vec3, Vec3)>]) -> Option<Self> {
        // Kinematic targets can retain ragdoll mass for restoration.
        if !b.is_dynamic() && b.mass > 0.0 {
            return None;
        }
        let linear_damping = if b.linear_damping == 0.0 {
            1.0
        } else {
            1.0 / (1.0 + h * b.linear_damping)
        };
        let angular_damping = if b.angular_damping == 0.0 {
            1.0
        } else {
            1.0 / (1.0 + h * b.angular_damping)
        };
        let gravity_scale = if b.inv_mass > 0.0 { b.gravity_scale } else { 0.0 };
        let mut dv = Vec3::blend2(h * b.inv_mass, b.force, h * gravity_scale, gravity);
        let dw = b.inv_inertia_world.mul_v(b.torque).scale(h);
        if b.motion_locks.any_linear() {
            dv = b.motion_locks.mask_linear(dv);
        }
        let (dv, dw) = external
            .get(b.local_index as usize)
            .copied()
            .flatten()
            .unwrap_or((dv, dw));
        Some(Self {
            dv,
            linear_damping,
            dw,
            angular_damping,
            locks: b.motion_locks,
            gyro_body: if b.gyroscopic { id } else { NULL },
        })
    }

    fn apply(&self, state: &mut BodyState, bodies: &[Body], h: f32) {
        state.v = mul_add(self.dv, self.linear_damping, state.v);
        state.w = mul_add(self.dw, self.angular_damping, state.w);
        if !self.locks.is_empty() {
            state.v = self.locks.mask_linear(state.v);
            state.w = self.locks.mask_angular(state.w);
        }

        if self.gyro_body != NULL {
            integrate_gyroscopic(state, &bodies[self.gyro_body as usize], h);
        }
    }
}

fn integrate_gyroscopic(state: &mut BodyState, b: &Body, h: f32) {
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

/// `v`, whose squared length is `length_sq`, scaled down to the speed `max`. A squared length past the
/// `f32` range would scale it to zero, so the direction then comes from a smaller copy.
pub(crate) fn clamp_speed(v: Vec3, length_sq: f32, max: f32) -> Vec3 {
    if length_sq == f32::INFINITY {
        let largest = det_max(det_max(v.x.abs(), v.y.abs()), v.z.abs());
        let small = Vec3::new(v.x / largest, v.y / largest, v.z / largest);
        return small.scale(max / sqrt(small.length_squared()));
    }
    v.scale(max / sqrt(length_sq))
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
    let max_linear_speed_sq = max_linear_speed * max_linear_speed;
    let max_angular_speed = MAX_ROTATION * ctx.inv_dt;
    let max_angular_speed_sq = max_angular_speed * max_angular_speed;
    let len = states.len();
    for (state, &body_id) in states.iter_mut().zip(awake_bodies[start..start + len].iter()) {
        let v2 = state.v.length_squared();
        if v2 > max_linear_speed_sq
            && (ctx.bullet_speed == BulletSpeed::WorldLimit || !bodies[body_id as usize].is_bullet)
        {
            state.v = clamp_speed(state.v, v2, max_linear_speed);
        }
        let w2 = state.w.length_squared();
        if w2 > max_angular_speed_sq && !bodies[body_id as usize].allow_fast_rotation {
            state.w = clamp_speed(state.w, w2, max_angular_speed);
        }
        state.dp = mul_add(state.dp, h, state.v);
        if state.w.x.to_bits() != 0
            || state.w.y.to_bits() != 0
            || state.w.z.to_bits() != 0
            || state.dq != Quaternion::IDENTITY
        {
            state.dq = state.dq.integrate(state.w.scale(h));
        }
    }
}

/// Velocity integration for the awake bodies at `indices` (one substep-rate batch); each body runs
/// the same per-body kernel as the contiguous range form.
fn integrate_velocities(world: &World, states: &mut [BodyState], indices: &[usize], ctx: &StepContext) {
    let awake = &world.sets[AWAKE_SET as usize].bodies;
    for &index in indices {
        let id = awake[index];
        if let Some(step) = VelocityStep::prepare(
            &world.bodies[id as usize],
            id,
            ctx.h,
            ctx.gravity,
            &world.solver_scratch.support.external,
        ) {
            step.apply(&mut states[index], &world.bodies, ctx.h);
        }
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
    /// Prepared contact manifold rows and joints solved.
    pub constraints: usize,
    /// Of those, contacts in the overflow color.
    pub overflow_constraints: usize,
    /// Awake bodies integrated.
    pub awake_bodies: usize,
    /// Contact manifold rows prepared in SIMD lane groups, excluding padding and repeated solves.
    pub wide_rows: usize,
    /// Contact manifold rows prepared individually, excluding joints and repeated solves.
    pub scalar_rows: usize,
    /// Stack islands whose previous support reactions passed the hold check without re-solving.
    pub held_islands: usize,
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
    /// Called in each substep right after the position deltas advance and before the relax pass,
    /// for a hook that moves its bodies itself and has to replace those deltas.
    fn post_integrate(&mut self, _world: &World, _states: &mut [BodyState], _ctx: &StepContext) {}
    /// Called once after the restitution pass, when that pass ran.
    fn post_restitution(&mut self, _world: &World, _states: &mut [BodyState], _ctx: &StepContext) {}
}

/// Crate-internal handle to a [`DetMath`] provider that preserves `Sync` when statically known.
#[derive(Clone, Copy)]
pub(crate) enum SolverMath<'a> {
    /// Statically `Sync` math provider (all built-in providers used by [`World::step`] and
    /// [`World::step_with`]), safe to carry into a persistent multi-worker solver session.
    Sync(&'a (dyn DetMath + Sync)),
    /// Caller-supplied `&dyn DetMath` from [`World::step_with_math`], kept on the calling thread.
    Local(&'a dyn DetMath),
}

impl<'a> SolverMath<'a> {
    #[inline(always)]
    pub fn as_dyn(self) -> &'a dyn DetMath {
        match self {
            Self::Sync(m) => m,
            Self::Local(m) => m,
        }
    }

    #[inline(always)]
    pub fn as_sync(self) -> Option<&'a (dyn DetMath + Sync)> {
        match self {
            Self::Sync(m) => Some(m),
            Self::Local(_) => None,
        }
    }
}

/// The constraint and velocity part of a step: writes the awake bodies' states into
/// `world.solver_scratch.states` for finalize.
///
/// Strict uses scalar lane groups on one thread without invoking the executor. Fast selects
/// its lane backend and workers through execution settings. Both retain the same row expressions
/// and overflow/color order. A non-default schedule or disabled Fast grouping uses scalar rows.
#[inline]
pub(crate) fn body_active_in_filter(
    bodies: &[crate::body::Body],
    filter: Option<&[bool]>,
    body_id: i32,
) -> bool {
    match filter {
        None => true,
        Some(mask) => {
            let idx = body_id as usize;
            bodies
                .get(idx)
                .is_some_and(|b| b.body_type != crate::body::BodyType::Dynamic)
                || mask.get(idx).copied().unwrap_or(false)
        }
    }
}

pub(crate) fn solve_contacts(
    world: &mut World,
    ctx: &StepContext,
    math: SolverMath<'_>,
    hook: Option<&mut dyn SubstepConstraintHook>,
    executor: &dyn TaskExecutor,
    active_filter: Option<&[bool]>,
) -> SolveStats {
    world.hit_candidates.clear();
    support::prepare(world, ctx, math.as_dyn(), hook.is_some(), active_filter);
    if active_filter.is_none()
        && world.schedule.is_default()
        && (world.def.mode == Mode::Strict || world.exec.wide_solver)
    {
        return wide::dispatch::solve_staged(world, ctx, math, hook, executor);
    }
    solve_reference(world, ctx, math.as_dyn(), hook, active_filter)
}

/// The scalar reference solver (Box3D's `b3SolverStep`, single-threaded), optionally running a
/// [`SubstepConstraintHook`] inside each substep.
fn solve_reference(
    world: &mut World,
    ctx: &StepContext,
    math: &dyn DetMath,
    mut hook: Option<&mut dyn SubstepConstraintHook>,
    active_filter: Option<&[bool]>,
) -> SolveStats {
    let _span = tracing::trace_span!("phys_core.solve").entered();
    let awake_count = match active_filter {
        None => world.sets[AWAKE_SET as usize].bodies.len(),
        Some(_) => world.sets[AWAKE_SET as usize]
            .bodies
            .iter()
            .filter(|&&id| body_active_in_filter(&world.bodies, active_filter, id))
            .count(),
    };
    let mut states = core::mem::take(&mut world.solver_scratch.states);
    states.clear();
    states.extend(world.sets[AWAKE_SET as usize].bodies.iter().map(|&id| {
        world
            .solver_scratch
            .support
            .body_state(&world.bodies[id as usize])
    }));

    // Overflow first, then the colors in index order, reusing solver scratch buffers.
    let mut order = core::mem::take(&mut world.solver_scratch.contact_order);
    order.clear();
    order.extend_from_slice(&world.graph.colors[OVERFLOW_INDEX].contacts);
    let overflow_constraints = order.len();
    for color in world.graph.colors.iter().take(OVERFLOW_INDEX) {
        order.extend_from_slice(&color.contacts);
    }
    let mut joint_color_lists = core::mem::take(&mut world.solver_scratch.joint_color_lists);
    let mut joint_order = core::mem::take(&mut world.solver_scratch.joint_order);
    world
        .joints
        .fill_stage_order(&mut joint_color_lists, &mut joint_order);
    let mut joint_bodies = core::mem::take(&mut world.solver_scratch.joint_bodies);
    joint_bodies.clear();
    if !joint_order.is_empty() {
        joint_bodies.extend(world.bodies.iter().map(|b| JointBody {
            transform: b.transform,
            center: b.center,
            local_center: b.local_center,
            inv_mass: if b.motion_locks.all_linear() {
                0.0
            } else {
                b.inv_mass
            },
            inv_inertia_world: b.inv_inertia_world,
            state_index: if b.set_index == AWAKE_SET {
                b.local_index
            } else {
                NULL
            },
        }));
    }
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
    let mut scalar_rows = 0;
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
                .filter(|&(_, &id)| {
                    body_multiplier(world, id) == multiplier
                        && body_active_in_filter(&world.bodies, active_filter, id)
                })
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
            StepContext::with_substeps(
                world,
                ctx.dt,
                ctx.substeps.saturating_mul(multiplier.factor()),
                ctx.bullet_speed,
            )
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
                if !body_active_in_filter(&world.bodies, active_filter, c.body_a())
                    || !body_active_in_filter(&world.bodies, active_filter, c.body_b())
                {
                    continue;
                }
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
                    scalar_rows += 1;
                }
            }
            for &id in &joint_order {
                if let Some(Some(j)) = world.joints.joints.get(id as usize)
                    && (!body_active_in_filter(&world.bodies, active_filter, j.body_a)
                        || !body_active_in_filter(&world.bodies, active_filter, j.body_b))
                {
                    continue;
                }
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
            let _slop_span = tracing::trace_span!("phys_core.recover_static_slop").entered();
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
            drop(_slop_span);
            integrate_positions(world, &mut states, &indices, ctx);
            if let Some(h) = batch_hook.as_deref_mut() {
                h.post_integrate(world, &mut states, ctx);
            }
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
        let any_restitution = contacts_by_band.iter().flatten().any(|c| c.has_restitution());
        if ctx.restitution_iterations > 0 && any_restitution {
            for _ in 0..ctx.restitution_iterations {
                for c in contacts_by_band.iter_mut().flatten() {
                    contact::restitution(c, &mut states, ctx);
                }
            }
            if let Some(h) = batch_hook {
                h.post_restitution(world, &mut states, ctx);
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
        wide_rows: 0,
        scalar_rows,
        held_islands: world.solver_scratch.support.held_islands,
    };
    world.solver_scratch.contact_order = order;
    world.solver_scratch.joint_color_lists = joint_color_lists;
    world.solver_scratch.joint_order = joint_order;
    world.solver_scratch.joint_bodies = joint_bodies;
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
    #[derive(Debug, Default, PartialEq, Eq)]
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
    fn mixed_feature_world(mode: Mode) -> World {
        use crate::geom::mesh::{Mesh, MeshData, MeshDef};
        use crate::joint::JointProfile;
        use crate::ragdoll::RagdollSettings;
        use crate::{BodyDef, BodyType, MotionLocks, Shape, ShapeDef, WorldDef};
        use std::sync::Arc;

        let mut world = World::new(WorldDef {
            mode,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let flat = MeshData::create_grid(32, 16, 1.0, 1, true).expect("mesh floor");
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::mesh(Mesh::from_data(Arc::new(flat)))),
            ))
            .expect("floor body");
        // Two sloped faces give a box two different contact normals on one mesh body.
        let vertices = [
            Vec3::new(-1.0, 0.2, -1.0),
            Vec3::new(0.0, 0.0, -1.0),
            Vec3::new(1.0, 0.2, -1.0),
            Vec3::new(-1.0, 0.2, 1.0),
            Vec3::new(0.0, 0.0, 1.0),
            Vec3::new(1.0, 0.2, 1.0),
        ];
        let indices = [0, 3, 4, 0, 4, 1, 1, 4, 5, 1, 5, 2];
        let valley = MeshData::build(&MeshDef::new(&vertices, &indices)).expect("valley mesh");
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(0.0, 1.0, 0.0),
                ShapeDef::new(Shape::mesh(Mesh::from_data(Arc::new(valley)))),
            ))
            .expect("valley body");
        world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, 1.55, 0.0),
                ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
            ))
            .expect("box spanning valley");
        RagdollSettings::humanoid(Vec3::new(-4.0, 0.5, 0.0), JointProfile::JOINT_HEAVY)
            .create_ragdoll(&mut world, 0)
            .expect("ragdoll");
        for x in 0..4 {
            for layer in 0..3 {
                world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(3.0 + x as f32 * 1.5, 0.49 + layer as f32, -3.0),
                        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
                    ))
                    .expect("regular box");
            }
        }
        let locked = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(3.0, 0.49, 1.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        );
        let locked = world.create_body(&locked).expect("locked box");
        world.set_motion_locks(
            locked,
            MotionLocks {
                linear_x: true,
                angular_z: true,
                ..MotionLocks::NONE
            },
        );
        let mut hit = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(5.0, 0.49, 1.0),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        );
        hit.shape.enable_hit_events = true;
        hit.linear_velocity.y = -2.0;
        world.create_body(&hit).expect("hit-event box");
        world
    }

    #[test]
    fn mixed_feature_world_strict_equals_fast_every_step() {
        use crate::contact::sim::SIM_ENABLE_HIT_EVENT;
        use crate::{ExecConfig, SimdWidth, StateHash};
        const STEPS: usize = 30;
        const DT: f32 = 1.0 / 60.0;
        let mut strict = mixed_feature_world(Mode::Strict);
        let mut hook = CountingHook::default();
        let mut reference = Vec::with_capacity(STEPS);
        let mut saw_multiple_manifolds = false;
        let mut saw_hit_contact = false;
        for _ in 0..STEPS {
            strict.step_with_hook(DT, &mut hook);
            reference.push(strict.state_hash());
            for c in strict.contacts.iter().filter(|c| c.alive) {
                saw_multiple_manifolds |= c.sim.manifold_count > 1;
                saw_hit_contact |= c.sim.flags & SIM_ENABLE_HIT_EVENT != 0;
            }
        }
        assert!(
            saw_multiple_manifolds,
            "fixture must exercise several manifolds on one contact"
        );
        assert!(saw_hit_contact, "fixture must exercise hit-event contact rows");
        assert!(strict.joint_count() > 0);
        assert!(strict.bodies.iter().any(|b| b.motion_locks.any_linear()));
        let mut missing_wide = Vec::new();
        for width in [
            SimdWidth::Scalar4,
            SimdWidth::Scalar8,
            SimdWidth::W4,
            SimdWidth::W8,
            SimdWidth::Auto,
        ] {
            for workers in [1, 2, 4, 8, 16] {
                let mut fast = mixed_feature_world(Mode::Fast);
                fast.set_exec_config(ExecConfig {
                    wide_solver: true,
                    worker_count: workers,
                    simd_width: width,
                    ..ExecConfig::default()
                });
                let mut fast_hook = CountingHook::default();
                let mut wide_rows = 0;
                for (step, &expected) in reference.iter().enumerate() {
                    fast.step_with_hook(DT, &mut fast_hook);
                    assert_eq!(
                        fast.state_hash(),
                        expected,
                        "step {step}, {width:?}, {workers} workers"
                    );
                    wide_rows += fast.last_solve_stats().wide_rows;
                }
                assert_eq!(fast_hook, hook, "hook stages: {width:?}, {workers} workers");
                fast.validate().expect("valid mixed world");
                if wide_rows == 0 {
                    missing_wide.push((width, workers));
                }
            }
        }
        assert!(
            missing_wide.is_empty(),
            "mixed worlds used no wide rows: {missing_wide:?}"
        );
    }

    #[test]
    fn one_special_contact_does_not_demote_the_world() {
        use crate::joint::DistanceJointDef;
        use crate::{BodyDef, BodyType, ExecConfig, Shape, ShapeDef, WorldDef};
        let mut world = World::new(WorldDef {
            mode: Mode::Fast,
            enable_sleep: false,
            ..WorldDef::default()
        });
        world.set_exec_config(ExecConfig {
            wide_solver: true,
            ..ExecConfig::default()
        });
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
            ))
            .expect("floor");
        let mut boxes = Vec::with_capacity(2000);
        for i in 0..2000 {
            let mut def = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new((i % 50) as f32 * 2.0, 0.49, (i / 50) as f32 * 2.0),
                ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
            );
            def.shape.enable_hit_events = i == 1999;
            boxes.push(world.create_body(&def).expect("box"));
        }
        world
            .create_distance_joint(
                boxes[0],
                boxes[1],
                &DistanceJointDef {
                    length: 2.0,
                    ..DistanceJointDef::default()
                },
            )
            .expect("one joint");
        world.step(1.0 / 60.0);
        let stats = world.last_solve_stats();
        let total = stats.wide_rows + stats.scalar_rows;
        assert_eq!(total, 2000, "all boxes must contact the ground");
        assert!(
            stats.wide_rows * 100 >= total * 95,
            "wide coverage below 95 percent: {stats:?}"
        );
    }

    #[test]
    fn scalar_packaging_and_schedule_fallback_keep_canonical_results() {
        use crate::{BodyId, ExecConfig, SimdWidth, StateHash};
        for scheduled in [false, true] {
            let mut strict = mixed_feature_world(Mode::Strict);
            let mut scalar = mixed_feature_world(Mode::Fast);
            let mut wide = mixed_feature_world(Mode::Fast);
            scalar.set_exec_config(ExecConfig {
                wide_solver: false,
                force_scalar_sat: true,
                ..ExecConfig::default()
            });
            wide.set_exec_config(ExecConfig {
                worker_count: 4,
                simd_width: SimdWidth::Auto,
                force_scalar_sat: true,
                ..ExecConfig::default()
            });
            if scheduled {
                for world in [&mut strict, &mut scalar, &mut wide] {
                    let dynamic = world
                        .bodies
                        .iter()
                        .position(Body::is_dynamic)
                        .expect("dynamic body");
                    let id = BodyId::from_raw(dynamic as i32);
                    world
                        .set_body_substep_multiplier(id, schedule::SubstepMultiplier::Two)
                        .expect("substep request");
                    world
                        .set_contact_priority(BodyId::from_raw(0), id, 2)
                        .expect("priority request");
                }
            }
            for tick in 0..30 {
                strict.step(1.0 / 60.0);
                scalar.step(1.0 / 60.0);
                wide.step(1.0 / 60.0);
                assert_eq!(
                    strict.state_hash(),
                    scalar.state_hash(),
                    "scalar tick {tick}, scheduled={scheduled}"
                );
                assert_eq!(
                    strict.state_hash(),
                    wide.state_hash(),
                    "wide tick {tick}, scheduled={scheduled}"
                );
                if scheduled {
                    assert_eq!(wide.last_solve_stats().wide_rows, 0);
                }
            }
            if !scheduled {
                assert!(wide.last_solve_stats().wide_rows > 0);
            }
        }
    }

    #[test]
    fn planar_motion_locks_keep_contact_rows_wide() {
        use crate::{BodyDef, BodyType, ExecConfig, MotionLocks, Shape, ShapeDef, StateHash, WorldDef};
        let build = |mode| {
            let mut world = World::new(WorldDef {
                mode,
                enable_sleep: false,
                ..WorldDef::default()
            });
            world
                .create_body(&BodyDef::new(
                    BodyType::Static,
                    Vec3::new(0.0, -0.5, 0.0),
                    ShapeDef::new(Shape::cuboid(10.0, 0.5, 10.0)),
                ))
                .expect("floor");
            for x in 0..8 {
                let id = world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(x as f32 - 4.0, 0.49, 0.0),
                        ShapeDef::new(Shape::cuboid(0.4, 0.5, 0.4)),
                    ))
                    .expect("box");
                world.set_motion_locks(
                    id,
                    MotionLocks {
                        linear_z: true,
                        angular_x: true,
                        angular_y: true,
                        ..MotionLocks::NONE
                    },
                );
            }
            world
        };
        let mut strict = build(Mode::Strict);
        let mut fast = build(Mode::Fast);
        fast.set_exec_config(ExecConfig {
            worker_count: 4,
            ..ExecConfig::default()
        });
        for _ in 0..60 {
            strict.step(1.0 / 60.0);
            fast.step(1.0 / 60.0);
            assert_eq!(strict.state_hash(), fast.state_hash());
            assert_eq!(fast.last_solve_stats().wide_rows, 8);
            assert_eq!(fast.last_solve_stats().scalar_rows, 0);
        }
    }
}
