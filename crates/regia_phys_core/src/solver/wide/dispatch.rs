// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/solver.c, src/wide4.c and src/wide8.c, MIT licence.
//! Wide SIMD backend dispatch and stage-synchronized multi-threaded solver execution.
//!
//! Both modes use canonical contact stages in overflow/color order. Supported colored contacts
//! execute in uniform lane groups; other contacts stay scalar within their own color. Strict
//! uses scalar lanes and one worker, while Fast selects a SIMD backend and worker count.

#![allow(unsafe_code)] // Runtime AVX2 target_feature entry points and disjoint parallel slice views.

use core::cell::UnsafeCell;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::Mode;
use crate::body::{Body, NULL};
use crate::constants::{OVERFLOW_INDEX, RELAX_ITERATIONS, SOLVER_ITERATIONS};
use crate::contact::Contact;
use crate::contact::sim::{ContactSim, SIM_ENABLE_HIT_EVENT};
use crate::det_math::DetMath;
use crate::graph::BitSet;
use crate::island::{AWAKE_SET, STATIC_SET};
use crate::joint::{JointBody, JointContext, JointSet};
use crate::linalg::{Quaternion, Vec3};
use crate::solver::contact::{self, ContactConstraint};
use crate::solver::sync_buf::SyncSlice;
use crate::solver::tasks::{TaskExecutor, block_partition, block_partition_with_factor};
use crate::solver::wide::contact::{
    ContactColdW, ContactFrictionW, ContactHotW, WideGroupMut, WideGroupRef, WideGroups, prepare_group,
    push_recompute_slice, push_reused_slice, recover_slice, relax_slice, restitution_slice, store_group,
    warm_start_slice,
};
use crate::solver::wide::lanes::{
    MAX_SIMD_WIDTH, ScalarW4, ScalarW8, SimdWide, SimdWidth, prefetch_offset, prefetch_read,
};
// det-scan: allow(arch_cfg): runtime AVX2 probe only used on x86_64
#[cfg(target_arch = "x86_64")]
use crate::solver::wide::lanes::is_avx2_available;
use crate::solver::{
    BodyState, SolveStats, SolverMath, StepContext, SubstepConstraintHook, VelocityStep,
    integrate_positions_range,
};
use crate::world::World;

// det-scan: allow(arch_cfg): platform seam for SSE2/AVX2 dispatch on x86_64
#[cfg(target_arch = "x86_64")]
use crate::solver::wide::lanes::avx2::Avx2W8;
// det-scan: allow(arch_cfg): platform seam for SSE2/AVX2 dispatch on x86_64
#[cfg(target_arch = "x86_64")]
use crate::solver::wide::lanes::sse2::Sse2W4;
// det-scan: allow(arch_cfg): platform seam for NEON dispatch on aarch64
#[cfg(target_arch = "aarch64")]
use crate::solver::wide::lanes::neon::NeonW4;

const MIN_WIDE_GROUP_RANGE: usize = 16;
const MIN_BODY_RANGE: usize = 256;
const SOLVER_BLOCKS_PER_WORKER: usize = 4;
const STAGE_DONE: usize = usize::MAX;

const OP_PREPARE: usize = 0;
const OP_INTEGRATE_VEL: usize = 1;
const OP_WARM_START: usize = 2;
const OP_PUSH_REUSED: usize = 3;
const OP_PUSH_RECOMPUTE: usize = 4;
const OP_RECOVER: usize = 5;
const OP_INTEGRATE_POS: usize = 6;
const OP_RELAX: usize = 7;
const OP_RESTITUTION: usize = 8;
const OP_STORE: usize = 9;

/// Spin iterations a stage waiter burns before it starts yielding its time slice.
///
/// Stage hand-offs normally land within a few microseconds, so a short spin keeps their latency
/// low. Past that, the thread being waited on has usually been descheduled (more workers than
/// free cores, an efficiency core, a busy shared task pool). Spinning then only takes CPU time
/// from that thread, so the waiter yields until the stage advances.
const STAGE_SPIN_LIMIT: u32 = 128;

/// Bounded spin, then `yield_now`, for the stage barrier.
struct StageBackoff {
    spins: u32,
}

impl StageBackoff {
    const fn new() -> Self {
        Self { spins: 0 }
    }

    /// Waits once: a pause hint while under [`STAGE_SPIN_LIMIT`], a scheduler yield after.
    #[inline]
    fn snooze(&mut self) {
        if self.spins < STAGE_SPIN_LIMIT {
            self.spins += 1;
            core::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }

    /// Restarts the spin budget after the awaited condition changed.
    #[inline]
    fn reset(&mut self) {
        self.spins = 0;
    }
}

/// Cache-line-aligned wrapper to prevent false sharing between concurrent stage atomics.
#[repr(align(64))]
struct CachePadded<T>(T);

/// One published parallel stage descriptor inside a persistent solver worker session.
///
/// Worker `0` writes the descriptor fields and resets `next_block`/`done_blocks` before advancing
/// the session's `published` counter with `Release` ordering; workers `1..` read them only after
/// observing `published > index` with `Acquire` ordering.
#[repr(align(64))]
struct WorkStage {
    op: AtomicUsize,
    start: AtomicUsize,
    end: AtomicUsize,
    block_size: AtomicUsize,
    block_count: AtomicUsize,
    next_block: CachePadded<AtomicUsize>,
    done_blocks: CachePadded<AtomicUsize>,
}

impl Default for WorkStage {
    fn default() -> Self {
        Self {
            op: AtomicUsize::new(0),
            start: AtomicUsize::new(0),
            end: AtomicUsize::new(0),
            block_size: AtomicUsize::new(0),
            block_count: AtomicUsize::new(0),
            next_block: CachePadded(AtomicUsize::new(0)),
            done_blocks: CachePadded(AtomicUsize::new(0)),
        }
    }
}

/// Exclusive mutable reference accessed only by worker `0` between stage barriers.
struct WorkerZeroMut<'a, T>(UnsafeCell<&'a mut T>);

// SAFETY: only worker `0` dereferences the inner `&mut T` while all other workers are idle between
// stage barriers, and `T: Send` permits moving exclusive access to worker `0`.
unsafe impl<T: Send> Sync for WorkerZeroMut<'_, T> {}

impl<'a, T> WorkerZeroMut<'a, T> {
    fn new(value: &'a mut T) -> Self {
        Self(UnsafeCell::new(value))
    }

    /// Access the inner value mutably on worker `0` between stage barriers.
    ///
    /// # Safety
    /// Must only be called on worker `0` while no other worker accesses the value, and must not be
    /// re-entered while `f` is executing.
    #[inline(always)]
    unsafe fn with_mut<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        // SAFETY: caller upholds worker-0 exclusivity and non-reentrant access.
        f(unsafe { &mut **self.0.get() })
    }
}

/// Backend-typed reusable wide-constraint buffers kept on `World` across steps to avoid per-step
/// multi-megabyte heap allocations and page faults.
#[derive(Default)]
enum WideScratch {
    #[default]
    Empty,
    Scalar4(WideGroups<ScalarW4>),
    Scalar8(WideGroups<ScalarW8>),
    // det-scan: allow(arch_cfg): SSE2 scratch slot on x86_64
    #[cfg(target_arch = "x86_64")]
    Sse2(WideGroups<Sse2W4>),
    // det-scan: allow(arch_cfg): AVX2 scratch slot on x86_64
    #[cfg(target_arch = "x86_64")]
    Avx2(WideGroups<Avx2W8>),
    // det-scan: allow(arch_cfg): NEON scratch slot on aarch64
    #[cfg(target_arch = "aarch64")]
    Neon(WideGroups<NeonW4>),
}

/// Reusable solver scratch buffers owned by [`World`] (excluded from hashing and snapshots).
#[derive(Default)]
pub(crate) struct SolverScratch {
    pub states: Vec<BodyState>,
    pub(crate) support: super::super::support::Scratch,
    pub(crate) contact_order: Vec<i32>,
    pub(crate) joint_order: Vec<i32>,
    pub(crate) joint_bodies: Vec<JointBody>,
    pub(crate) joint_color_lists: Vec<Vec<i32>>,
    velocities: Vec<Option<VelocityStep>>,
    scalar: Vec<ContactConstraint>,
    sources: Vec<[i32; MAX_SIMD_WIDTH]>,
    classes: Vec<Vec<i32>>,
    stages: Vec<StageSlot>,
    recovery_stages: Vec<StageSlot>,
    work_stages: Vec<WorkStage>,
    static_convex_bits: BitSet,
    wide: WideScratch,
}

impl Clone for SolverScratch {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl core::fmt::Debug for SolverScratch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SolverScratch")
            .field("states_len", &self.states.len())
            .finish()
    }
}

/// Typed access to the matching [`WideScratch`] variant for backend `W`.
trait WideScratchSlot: WideStageOps {
    fn wide_groups_mut(scratch: &mut WideScratch) -> &mut WideGroups<Self>;
}

impl WideScratchSlot for ScalarW4 {
    fn wide_groups_mut(scratch: &mut WideScratch) -> &mut WideGroups<Self> {
        if !matches!(scratch, WideScratch::Scalar4(_)) {
            *scratch = WideScratch::Scalar4(WideGroups::new());
        }
        match scratch {
            WideScratch::Scalar4(v) => v,
            _ => unreachable!(),
        }
    }
}

impl WideScratchSlot for ScalarW8 {
    fn wide_groups_mut(scratch: &mut WideScratch) -> &mut WideGroups<Self> {
        if !matches!(scratch, WideScratch::Scalar8(_)) {
            *scratch = WideScratch::Scalar8(WideGroups::new());
        }
        match scratch {
            WideScratch::Scalar8(v) => v,
            _ => unreachable!(),
        }
    }
}

// det-scan: allow(arch_cfg): SSE2 scratch slot on x86_64
#[cfg(target_arch = "x86_64")]
impl WideScratchSlot for Sse2W4 {
    fn wide_groups_mut(scratch: &mut WideScratch) -> &mut WideGroups<Self> {
        if !matches!(scratch, WideScratch::Sse2(_)) {
            *scratch = WideScratch::Sse2(WideGroups::new());
        }
        match scratch {
            WideScratch::Sse2(v) => v,
            _ => unreachable!(),
        }
    }
}

// det-scan: allow(arch_cfg): AVX2 scratch slot on x86_64
#[cfg(target_arch = "x86_64")]
impl WideScratchSlot for Avx2W8 {
    fn wide_groups_mut(scratch: &mut WideScratch) -> &mut WideGroups<Self> {
        if !matches!(scratch, WideScratch::Avx2(_)) {
            *scratch = WideScratch::Avx2(WideGroups::new());
        }
        match scratch {
            WideScratch::Avx2(v) => v,
            _ => unreachable!(),
        }
    }
}

// det-scan: allow(arch_cfg): NEON scratch slot on aarch64
#[cfg(target_arch = "aarch64")]
impl WideScratchSlot for NeonW4 {
    fn wide_groups_mut(scratch: &mut WideScratch) -> &mut WideGroups<Self> {
        if !matches!(scratch, WideScratch::Neon(_)) {
            *scratch = WideScratch::Neon(WideGroups::new());
        }
        match scratch {
            WideScratch::Neon(v) => v,
            _ => unreachable!(),
        }
    }
}

/// Disjoint-access parallel handles for the three wide-group SoA arrays.
struct SyncWideGroups<'a, W: SimdWide> {
    hot: SyncSlice<'a, ContactHotW<W>>,
    friction: SyncSlice<'a, ContactFrictionW<W>>,
    cold: SyncSlice<'a, ContactColdW<W>>,
}

impl<W: SimdWide> Clone for SyncWideGroups<'_, W> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}

impl<W: SimdWide> Copy for SyncWideGroups<'_, W> {}

impl<'a, W: SimdWide> SyncWideGroups<'a, W> {
    #[inline(always)]
    fn from_groups(groups: &'a mut WideGroups<W>) -> Self {
        Self {
            hot: SyncSlice::from_slice(&mut groups.hot),
            friction: SyncSlice::from_slice(&mut groups.friction),
            cold: SyncSlice::from_slice(&mut groups.cold),
        }
    }
}

/// Mutable subslice triplet over the hot, friction and cold wide-group arrays.
struct WideSlicesMut<'a, W: SimdWide> {
    hot: &'a mut [ContactHotW<W>],
    friction: &'a mut [ContactFrictionW<W>],
    cold: &'a mut [ContactColdW<W>],
}

/// Shared subslice triplet over the hot, friction and cold wide-group arrays.
struct WideSlicesRef<'a, W: SimdWide> {
    hot: &'a [ContactHotW<W>],
    friction: &'a [ContactFrictionW<W>],
    cold: &'a [ContactColdW<W>],
}

/// Per-backend stage entry points.
///
/// Implementing each stage hook per backend lets `Avx2W8` wrap its loops in
/// `#[target_feature(enable = "avx2")]` so LLVM emits pure 256-bit YMM code even when invoked from
/// worker-thread closures.
trait WideStageOps: SimdWide {
    fn prepare_range(
        groups: WideSlicesMut<'_, Self>,
        sources: &[[i32; MAX_SIMD_WIDTH]],
        bodies: &[Body],
        contacts: &[Contact],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) -> bool {
        let mut any_restitution = false;
        let len = sources.len();
        for (i, (((h, f), c), ids)) in groups
            .hot
            .iter_mut()
            .zip(groups.friction.iter_mut())
            .zip(groups.cold.iter_mut())
            .zip(sources.iter())
            .enumerate()
        {
            if i + 2 < len {
                for &cid in &sources[i + 2][..Self::LANES] {
                    if cid != NULL {
                        let contact = &contacts[cid as usize];
                        prefetch_read(contact);
                        prefetch_offset(contact, 128);
                    }
                }
            }
            if i + 1 < len {
                for &cid in &sources[i + 1][..Self::LANES] {
                    if cid != NULL {
                        let contact = &contacts[cid as usize];
                        let ba = &bodies[contact.body_a() as usize];
                        let bb = &bodies[contact.body_b() as usize];
                        prefetch_read(ba);
                        prefetch_offset(ba, 64);
                        prefetch_read(bb);
                        prefetch_offset(bb, 64);
                    }
                }
            }
            any_restitution |= prepare_group::<Self>(
                WideGroupMut {
                    hot: h,
                    friction: f,
                    cold: c,
                },
                ids,
                0,
                bodies,
                contacts,
                states,
                ctx,
            );
        }
        any_restitution
    }

    fn warm_start_range(groups: WideSlicesRef<'_, Self>, states: SyncSlice<'_, BodyState>) {
        warm_start_slice::<Self>(groups.hot, groups.friction, groups.cold, states);
    }

    fn push_range(
        groups: WideSlicesMut<'_, Self>,
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
        reuse_separation: bool,
    ) {
        if reuse_separation {
            push_reused_slice::<Self>(groups.hot, groups.cold, states, ctx);
        } else {
            push_recompute_slice::<Self>(groups.hot, groups.friction, groups.cold, states, ctx);
        }
    }

    fn relax_range(groups: WideSlicesMut<'_, Self>, states: SyncSlice<'_, BodyState>, ctx: &StepContext) {
        relax_slice::<Self>(groups.hot, groups.friction, groups.cold, states, ctx);
    }

    fn restitution_range(
        groups: WideSlicesMut<'_, Self>,
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) {
        restitution_slice::<Self>(groups.hot, groups.friction, groups.cold, states, ctx);
    }

    fn recover_range(
        groups: WideSlicesMut<'_, Self>,
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) -> bool {
        recover_slice::<Self>(groups.hot, groups.cold, states, ctx)
    }

    fn store_range(
        groups: WideSlicesRef<'_, Self>,
        sources: &[[i32; MAX_SIMD_WIDTH]],
        contacts: SyncSlice<'_, Contact>,
    ) {
        let len = sources.len();
        for (i, (((h, f), c), ids)) in groups
            .hot
            .iter()
            .zip(groups.friction.iter())
            .zip(groups.cold.iter())
            .zip(sources.iter())
            .enumerate()
        {
            if i + 2 < len {
                for &cid in &sources[i + 2][..Self::LANES] {
                    if cid != NULL {
                        contacts.prefetch_contact(cid);
                    }
                }
            }
            store_group::<Self>(
                WideGroupRef {
                    hot: h,
                    friction: f,
                    cold: c,
                },
                ids,
                0,
                contacts,
            );
        }
    }
}

impl WideStageOps for ScalarW4 {}
impl WideStageOps for ScalarW8 {}

// det-scan: allow(arch_cfg): SSE2 stage dispatch on x86_64
#[cfg(target_arch = "x86_64")]
impl WideStageOps for Sse2W4 {}

// det-scan: allow(arch_cfg): NEON stage dispatch on aarch64
#[cfg(target_arch = "aarch64")]
impl WideStageOps for NeonW4 {}

// det-scan: allow(arch_cfg): AVX2 stage dispatch on x86_64
#[cfg(target_arch = "x86_64")]
mod avx2_dispatch {
    use super::*;

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_staged` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn prepare_avx2(
        groups: WideSlicesMut<'_, Avx2W8>,
        sources: &[[i32; MAX_SIMD_WIDTH]],
        bodies: &[Body],
        contacts: &[Contact],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) -> bool {
        let mut any_restitution = false;
        let len = sources.len();
        for (i, (((h, f), c), ids)) in groups
            .hot
            .iter_mut()
            .zip(groups.friction.iter_mut())
            .zip(groups.cold.iter_mut())
            .zip(sources.iter())
            .enumerate()
        {
            if i + 2 < len {
                for &cid in &sources[i + 2][..Avx2W8::LANES] {
                    if cid != NULL {
                        let contact = &contacts[cid as usize];
                        prefetch_read(contact);
                        prefetch_offset(contact, 128);
                    }
                }
            }
            if i + 1 < len {
                for &cid in &sources[i + 1][..Avx2W8::LANES] {
                    if cid != NULL {
                        let contact = &contacts[cid as usize];
                        let ba = &bodies[contact.body_a() as usize];
                        let bb = &bodies[contact.body_b() as usize];
                        prefetch_read(ba);
                        prefetch_offset(ba, 64);
                        prefetch_read(bb);
                        prefetch_offset(bb, 64);
                    }
                }
            }
            any_restitution |= prepare_group::<Avx2W8>(
                WideGroupMut {
                    hot: h,
                    friction: f,
                    cold: c,
                },
                ids,
                0,
                bodies,
                contacts,
                states,
                ctx,
            );
        }
        any_restitution
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_staged` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn warm_start_avx2(groups: WideSlicesRef<'_, Avx2W8>, states: SyncSlice<'_, BodyState>) {
        warm_start_slice::<Avx2W8>(groups.hot, groups.friction, groups.cold, states);
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_staged` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn push_avx2(
        groups: WideSlicesMut<'_, Avx2W8>,
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
        reuse_separation: bool,
    ) {
        if reuse_separation {
            push_reused_slice::<Avx2W8>(groups.hot, groups.cold, states, ctx);
        } else {
            push_recompute_slice::<Avx2W8>(groups.hot, groups.friction, groups.cold, states, ctx);
        }
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_staged` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn relax_avx2(
        groups: WideSlicesMut<'_, Avx2W8>,
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) {
        relax_slice::<Avx2W8>(groups.hot, groups.friction, groups.cold, states, ctx);
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_staged` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn restitution_avx2(
        groups: WideSlicesMut<'_, Avx2W8>,
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) {
        restitution_slice::<Avx2W8>(groups.hot, groups.friction, groups.cold, states, ctx);
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: the backend is selected only after the runtime AVX2 probe succeeds.
    unsafe fn recover_avx2(
        groups: WideSlicesMut<'_, Avx2W8>,
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) -> bool {
        recover_slice::<Avx2W8>(groups.hot, groups.cold, states, ctx)
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_staged` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn store_avx2(
        groups: WideSlicesRef<'_, Avx2W8>,
        sources: &[[i32; MAX_SIMD_WIDTH]],
        contacts: SyncSlice<'_, Contact>,
    ) {
        let len = sources.len();
        for (i, (((h, f), c), ids)) in groups
            .hot
            .iter()
            .zip(groups.friction.iter())
            .zip(groups.cold.iter())
            .zip(sources.iter())
            .enumerate()
        {
            if i + 2 < len {
                for &cid in &sources[i + 2][..Avx2W8::LANES] {
                    if cid != NULL {
                        contacts.prefetch_contact(cid);
                    }
                }
            }
            store_group::<Avx2W8>(
                WideGroupRef {
                    hot: h,
                    friction: f,
                    cold: c,
                },
                ids,
                0,
                contacts,
            );
        }
    }

    impl WideStageOps for Avx2W8 {
        fn prepare_range(
            groups: WideSlicesMut<'_, Self>,
            sources: &[[i32; MAX_SIMD_WIDTH]],
            bodies: &[Body],
            contacts: &[Contact],
            states: SyncSlice<'_, BodyState>,
            ctx: &StepContext,
        ) -> bool {
            // SAFETY: `solve_staged` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { prepare_avx2(groups, sources, bodies, contacts, states, ctx) }
        }

        fn warm_start_range(groups: WideSlicesRef<'_, Self>, states: SyncSlice<'_, BodyState>) {
            // SAFETY: `solve_staged` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { warm_start_avx2(groups, states) }
        }

        fn push_range(
            groups: WideSlicesMut<'_, Self>,
            states: SyncSlice<'_, BodyState>,
            ctx: &StepContext,
            reuse_separation: bool,
        ) {
            // SAFETY: `solve_staged` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { push_avx2(groups, states, ctx, reuse_separation) }
        }

        fn relax_range(groups: WideSlicesMut<'_, Self>, states: SyncSlice<'_, BodyState>, ctx: &StepContext) {
            // SAFETY: `solve_staged` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { relax_avx2(groups, states, ctx) }
        }

        fn restitution_range(
            groups: WideSlicesMut<'_, Self>,
            states: SyncSlice<'_, BodyState>,
            ctx: &StepContext,
        ) {
            // SAFETY: `solve_staged` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { restitution_avx2(groups, states, ctx) }
        }

        fn recover_range(
            groups: WideSlicesMut<'_, Self>,
            states: SyncSlice<'_, BodyState>,
            ctx: &StepContext,
        ) -> bool {
            // SAFETY: the backend is selected only after the runtime AVX2 probe succeeds.
            unsafe { recover_avx2(groups, states, ctx) }
        }

        fn store_range(
            groups: WideSlicesRef<'_, Self>,
            sources: &[[i32; MAX_SIMD_WIDTH]],
            contacts: SyncSlice<'_, Contact>,
        ) {
            // SAFETY: `solve_staged` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { store_avx2(groups, sources, contacts) }
        }
    }
}

/// Solve default-schedule contacts using bit-identical 4-wide SIMD lanes in Strict (single-threaded,
/// ignoring `ExecConfig` and never invoking the executor) or the selected Fast backend. Writes awake
/// body states into `world.solver_scratch.states`.
pub(crate) fn solve_staged(
    world: &mut World,
    ctx: &StepContext,
    math: SolverMath<'_>,
    hook: Option<&mut dyn SubstepConstraintHook>,
    executor: &dyn TaskExecutor,
) -> SolveStats {
    if world.def.mode == Mode::Strict {
        // det-scan: allow(arch_cfg): platform seam selects bit-identical SSE2 on x86_64
        #[cfg(target_arch = "x86_64")]
        {
            return solve_dispatch::<Sse2W4>(world, ctx, math, hook, executor, 1);
        }
        // det-scan: allow(arch_cfg): platform seam selects bit-identical NEON on aarch64
        #[cfg(target_arch = "aarch64")]
        {
            return solve_dispatch::<NeonW4>(world, ctx, math, hook, executor, 1);
        }
        // det-scan: allow(arch_cfg): platform seam scalar fallback on other targets
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            return solve_dispatch::<ScalarW4>(world, ctx, math, hook, executor, 1);
        }
    }
    let workers = world.contact_workers(executor, || {
        world.graph.colors[..OVERFLOW_INDEX]
            .iter()
            .map(|color| color.contacts.len())
            .sum()
    });
    match world.exec.simd_width {
        SimdWidth::Scalar4 => solve_dispatch::<ScalarW4>(world, ctx, math, hook, executor, workers),
        SimdWidth::Scalar8 => solve_dispatch::<ScalarW8>(world, ctx, math, hook, executor, workers),
        SimdWidth::W4 => {
            // det-scan: allow(arch_cfg): platform seam selects SSE2 on x86_64
            #[cfg(target_arch = "x86_64")]
            {
                solve_dispatch::<Sse2W4>(world, ctx, math, hook, executor, workers)
            }
            // det-scan: allow(arch_cfg): platform seam selects NEON on aarch64
            #[cfg(target_arch = "aarch64")]
            {
                solve_dispatch::<NeonW4>(world, ctx, math, hook, executor, workers)
            }
            // det-scan: allow(arch_cfg): platform seam scalar fallback on other targets
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                solve_dispatch::<ScalarW4>(world, ctx, math, hook, executor, workers)
            }
        }
        SimdWidth::W8 => {
            // det-scan: allow(arch_cfg): platform seam selects runtime AVX2 on x86_64
            #[cfg(target_arch = "x86_64")]
            {
                if is_avx2_available() {
                    solve_dispatch::<Avx2W8>(world, ctx, math, hook, executor, workers)
                } else {
                    solve_dispatch::<ScalarW8>(world, ctx, math, hook, executor, workers)
                }
            }
            // det-scan: allow(arch_cfg): non-x86_64 fallback for 8-wide mode
            #[cfg(not(target_arch = "x86_64"))]
            {
                solve_dispatch::<ScalarW8>(world, ctx, math, hook, executor, workers)
            }
        }
        SimdWidth::Auto => {
            // det-scan: allow(arch_cfg): platform seam selects runtime AVX2 or SSE2 on x86_64
            #[cfg(target_arch = "x86_64")]
            {
                if is_avx2_available() {
                    solve_dispatch::<Avx2W8>(world, ctx, math, hook, executor, workers)
                } else {
                    solve_dispatch::<Sse2W4>(world, ctx, math, hook, executor, workers)
                }
            }
            // det-scan: allow(arch_cfg): platform seam selects NEON on aarch64
            #[cfg(target_arch = "aarch64")]
            {
                solve_dispatch::<NeonW4>(world, ctx, math, hook, executor, workers)
            }
            // det-scan: allow(arch_cfg): platform seam scalar fallback on other targets
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                solve_dispatch::<ScalarW4>(world, ctx, math, hook, executor, workers)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ContactStage {
    WarmStart,
    Push { reuse_separation: bool },
    Recover,
    Relax,
    Restitution,
}

/// A serial scalar range or a parallel range of disjoint groups in one color.
struct StageSlot {
    range: Range<usize>,
    scalar: bool,
    block_size: usize,
    block_count: usize,
    next_block: CachePadded<AtomicUsize>,
    done_blocks: CachePadded<AtomicUsize>,
}
impl StageSlot {
    fn new(range: Range<usize>, scalar: bool, workers: usize) -> Self {
        let count = range.len();
        let (block_size, block_count, _) = if scalar {
            (count, 1, 1)
        } else {
            block_partition_with_factor(count, MIN_WIDE_GROUP_RANGE, workers, SOLVER_BLOCKS_PER_WORKER)
        };
        Self {
            range,
            scalar,
            block_size,
            block_count,
            next_block: CachePadded(AtomicUsize::new(0)),
            done_blocks: CachePadded(AtomicUsize::new(0)),
        }
    }
}

#[inline(always)]
fn row_class_with_recovery(sim: &ContactSim, recovery: bool) -> usize {
    let count = sim.manifold.point_count;
    let sign_class = |x: f32| {
        if x == 0.0 {
            0
        } else if x > 0.0 {
            1
        } else {
            2
        }
    };
    ((count * 3 + sign_class(sim.rolling_resistance)) * 3 + sign_class(sim.restitution)) * 2
        + usize::from(recovery)
}

/// Point count and branch classes are constant in every active lane of a group.
#[cfg(test)]
pub(crate) fn row_class(contact: &Contact, bodies: &[Body]) -> usize {
    let recovery = super::contact::is_recovery_row(
        contact.sim.manifold.point_count,
        &bodies[contact.body_a() as usize],
        &bodies[contact.body_b() as usize],
    );
    row_class_with_recovery(&contact.sim, recovery)
}
const ROW_CLASSES: usize = (crate::constants::MAX_MANIFOLD_POINTS + 1) * 3 * 3 * 2;
const _: () = assert!(ROW_CLASSES <= 128);

fn row_can_group(contact: &Contact) -> bool {
    contact.sim.manifold_count == 1 && contact.sim.flags & SIM_ENABLE_HIT_EVENT == 0
}

/// Prepare rows in overflow/color order, retaining unsupported rows in their own color.
///
/// Returns `(stages, recovery_stages, wide_rows, any_wide_recovery)`.
fn prepare_layout<W: WideScratchSlot>(
    world: &World,
    scratch: &mut SolverScratch,
    ctx: &StepContext,
    workers: usize,
) -> (Vec<StageSlot>, Vec<StageSlot>, usize, bool) {
    scratch.scalar.clear();
    scratch.sources.clear();
    scratch.static_convex_bits.reset(world.bodies.len());
    let mut any_static_convex = false;
    for &id in &world.sets[STATIC_SET as usize].bodies {
        if contact::static_side_is_finite_convex(&world.bodies[id as usize]) {
            scratch.static_convex_bits.set(id);
            any_static_convex = true;
        }
    }
    let mut stages = core::mem::take(&mut scratch.stages);
    stages.clear();
    let mut recovery_stages = core::mem::take(&mut scratch.recovery_stages);
    recovery_stages.clear();
    let mut wide_rows = 0;
    let mut any_wide_recovery = false;
    for color in core::iter::once(OVERFLOW_INDEX).chain(0..OVERFLOW_INDEX) {
        let contacts = &world.graph.colors[color].contacts;
        if contacts.is_empty() {
            continue;
        }
        // Lazily initialize class buckets on first non-overflow contact so empty worlds hold 0 B.
        if color != OVERFLOW_INDEX && scratch.classes.len() < ROW_CLASSES {
            scratch.classes.resize_with(ROW_CLASSES, Vec::new);
        }
        let scalar_start = scratch.scalar.len();
        let wide_start = scratch.sources.len();
        let mut used_classes = 0u128;
        let mut color_scalar_recovery = false;
        for (k, &id) in contacts.iter().enumerate() {
            if k + 8 < contacts.len() {
                prefetch_read(&world.contacts[contacts[k + 8] as usize]);
            }
            let c = &world.contacts[id as usize];
            if color != OVERFLOW_INDEX && row_can_group(c) {
                let recovery = any_static_convex
                    && c.sim.manifold.point_count >= 2
                    && (scratch.static_convex_bits.get(c.body_a())
                        || scratch.static_convex_bits.get(c.body_b()));
                any_wide_recovery |= recovery;
                let cls = row_class_with_recovery(&c.sim, recovery);
                used_classes |= 1u128 << cls;
                scratch.classes[cls].push(id);
                wide_rows += 1;
            } else {
                for manifold in 0..c.sim.manifold_count {
                    let row = contact::prepare_from(
                        &world.bodies,
                        &world.contacts,
                        &scratch.states,
                        id,
                        manifold,
                        ctx,
                    );
                    color_scalar_recovery |= row.finite_convex_static && row.point_count >= 2;
                    scratch.scalar.push(row);
                }
            }
        }
        if scalar_start != scratch.scalar.len() {
            let scalar_range = scalar_start..scratch.scalar.len();
            if color_scalar_recovery {
                recovery_stages.push(StageSlot::new(scalar_range.clone(), true, workers));
            }
            stages.push(StageSlot::new(scalar_range, true, workers));
        }
        let mut mask = used_classes;
        while mask != 0 {
            let cls = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let class_start = scratch.sources.len();
            let class = &mut scratch.classes[cls];
            for chunk in class.chunks(W::LANES) {
                let mut ids = [NULL; MAX_SIMD_WIDTH];
                ids[..chunk.len()].copy_from_slice(chunk);
                scratch.sources.push(ids);
            }
            class.clear();
            if (cls & 1) != 0 && class_start != scratch.sources.len() {
                recovery_stages.push(StageSlot::new(class_start..scratch.sources.len(), false, workers));
            }
        }
        if wide_start != scratch.sources.len() {
            stages.push(StageSlot::new(wide_start..scratch.sources.len(), false, workers));
        }
    }
    (stages, recovery_stages, wide_rows, any_wide_recovery)
}

/// Serial contact stage execution (`workers <= 1`) with no atomic coordination or block splitting.
fn apply_contacts_serial<W: WideStageOps>(
    stage: ContactStage,
    slots: &[StageSlot],
    scalar: &mut [ContactConstraint],
    wide: &mut WideGroups<W>,
    states: &mut [BodyState],
    ctx: &StepContext,
) -> bool {
    let mut changed = false;
    for slot in slots {
        let range = slot.range.clone();
        if slot.scalar {
            for c in &mut scalar[range] {
                match stage {
                    ContactStage::WarmStart => contact::warm_start(c, states),
                    ContactStage::Push { .. } => contact::push(c, states, ctx),
                    ContactStage::Recover => changed |= contact::recover_static_slop(c, states, ctx),
                    ContactStage::Relax => contact::relax(c, states, ctx),
                    ContactStage::Restitution => contact::restitution(c, states, ctx),
                }
            }
        } else {
            let states_sync = SyncSlice::from_slice(states);
            match stage {
                ContactStage::WarmStart => W::warm_start_range(
                    WideSlicesRef {
                        hot: &wide.hot[range.clone()],
                        friction: &wide.friction[range.clone()],
                        cold: &wide.cold[range],
                    },
                    states_sync,
                ),
                ContactStage::Push { reuse_separation } => W::push_range(
                    WideSlicesMut {
                        hot: &mut wide.hot[range.clone()],
                        friction: &mut wide.friction[range.clone()],
                        cold: &mut wide.cold[range],
                    },
                    states_sync,
                    ctx,
                    reuse_separation,
                ),
                ContactStage::Recover => {
                    changed |= W::recover_range(
                        WideSlicesMut {
                            hot: &mut wide.hot[range.clone()],
                            friction: &mut wide.friction[range.clone()],
                            cold: &mut wide.cold[range],
                        },
                        states_sync,
                        ctx,
                    );
                }
                ContactStage::Relax => W::relax_range(
                    WideSlicesMut {
                        hot: &mut wide.hot[range.clone()],
                        friction: &mut wide.friction[range.clone()],
                        cold: &mut wide.cold[range],
                    },
                    states_sync,
                    ctx,
                ),
                ContactStage::Restitution => W::restitution_range(
                    WideSlicesMut {
                        hot: &mut wide.hot[range.clone()],
                        friction: &mut wide.friction[range.clone()],
                        cold: &mut wide.cold[range],
                    },
                    states_sync,
                    ctx,
                ),
            }
        }
    }
    changed
}

/// Shared data views for one persistent multi-worker solver session.
struct SessionContext<'a, W: WideStageOps> {
    bodies: &'a [Body],
    awake_bodies: &'a [i32],
    velocities: &'a [Option<VelocityStep>],
    sources: &'a [[i32; MAX_SIMD_WIDTH]],
    scalar: SyncSlice<'a, ContactConstraint>,
    wide: SyncWideGroups<'a, W>,
    states: SyncSlice<'a, BodyState>,
    contacts: SyncSlice<'a, Contact>,
    ctx: &'a StepContext,
    restitution: AtomicBool,
    recover_changed: AtomicBool,
}

impl<W: WideStageOps> SessionContext<'_, W> {
    fn run_wide_block(&self, op: usize, start: usize, end: usize) {
        match op {
            OP_PREPARE => {
                // SAFETY: prepare partitions groups across blocks; bodies, contacts and states are read-only.
                let rows = unsafe {
                    WideSlicesMut {
                        hot: self.wide.hot.subslice_mut(start..end),
                        friction: self.wide.friction.subslice_mut(start..end),
                        cold: self.wide.cold.subslice_mut(start..end),
                    }
                };
                // SAFETY: no thread writes `contacts` until the store stage after the prepare barrier.
                let contacts_ref = unsafe { self.contacts.subslice_ref(0..self.contacts.len()) };
                if W::prepare_range(
                    rows,
                    &self.sources[start..end],
                    self.bodies,
                    contacts_ref,
                    self.states,
                    self.ctx,
                ) {
                    self.restitution.store(true, Ordering::Relaxed);
                }
            }
            OP_INTEGRATE_VEL => {
                // SAFETY: body integration blocks partition `0..states.len()` disjointly.
                let states_sub = unsafe { self.states.subslice_mut(start..end) };
                for (velocity, state) in self.velocities[start..end].iter().zip(states_sub) {
                    if let Some(velocity) = velocity {
                        velocity.apply(state, self.bodies, self.ctx.h);
                    }
                }
            }
            OP_WARM_START => {
                // SAFETY: blocks partition this color's groups; graph coloring gives disjoint dynamic bodies.
                let rows = unsafe {
                    WideSlicesRef {
                        hot: self.wide.hot.subslice_ref(start..end),
                        friction: self.wide.friction.subslice_ref(start..end),
                        cold: self.wide.cold.subslice_ref(start..end),
                    }
                };
                W::warm_start_range(rows, self.states);
            }
            OP_PUSH_REUSED | OP_PUSH_RECOMPUTE => {
                // SAFETY: blocks partition this color's groups; graph coloring gives disjoint dynamic bodies.
                let rows = unsafe {
                    WideSlicesMut {
                        hot: self.wide.hot.subslice_mut(start..end),
                        friction: self.wide.friction.subslice_mut(start..end),
                        cold: self.wide.cold.subslice_mut(start..end),
                    }
                };
                W::push_range(rows, self.states, self.ctx, op == OP_PUSH_REUSED);
            }
            OP_RECOVER => {
                // SAFETY: blocks partition this color's groups; graph coloring gives disjoint dynamic bodies.
                let rows = unsafe {
                    WideSlicesMut {
                        hot: self.wide.hot.subslice_mut(start..end),
                        friction: self.wide.friction.subslice_mut(start..end),
                        cold: self.wide.cold.subslice_mut(start..end),
                    }
                };
                if W::recover_range(rows, self.states, self.ctx) {
                    self.recover_changed.store(true, Ordering::Relaxed);
                }
            }
            OP_INTEGRATE_POS => {
                // SAFETY: body integration blocks partition `0..states.len()` disjointly.
                let states_sub = unsafe { self.states.subslice_mut(start..end) };
                integrate_positions_range(self.bodies, self.awake_bodies, states_sub, start, self.ctx);
            }
            OP_RELAX => {
                // SAFETY: blocks partition this color's groups; graph coloring gives disjoint dynamic bodies.
                let rows = unsafe {
                    WideSlicesMut {
                        hot: self.wide.hot.subslice_mut(start..end),
                        friction: self.wide.friction.subslice_mut(start..end),
                        cold: self.wide.cold.subslice_mut(start..end),
                    }
                };
                W::relax_range(rows, self.states, self.ctx);
            }
            OP_RESTITUTION => {
                // SAFETY: blocks partition this color's groups; graph coloring gives disjoint dynamic bodies.
                let rows = unsafe {
                    WideSlicesMut {
                        hot: self.wide.hot.subslice_mut(start..end),
                        friction: self.wide.friction.subslice_mut(start..end),
                        cold: self.wide.cold.subslice_mut(start..end),
                    }
                };
                W::restitution_range(rows, self.states, self.ctx);
            }
            OP_STORE => {
                // SAFETY: store partitions groups across blocks, and each live contact id appears in one lane.
                let rows = unsafe {
                    WideSlicesRef {
                        hot: self.wide.hot.subslice_ref(start..end),
                        friction: self.wide.friction.subslice_ref(start..end),
                        cold: self.wide.cold.subslice_ref(start..end),
                    }
                };
                W::store_range(rows, &self.sources[start..end], self.contacts);
            }
            _ => unreachable!(),
        }
    }

    fn run_work_stage(&self, stage: &WorkStage) {
        let op = stage.op.load(Ordering::Relaxed);
        let range_start = stage.start.load(Ordering::Relaxed);
        let range_end = stage.end.load(Ordering::Relaxed);
        let block_size = stage.block_size.load(Ordering::Relaxed);
        let block_count = stage.block_count.load(Ordering::Relaxed);
        loop {
            if stage.next_block.0.load(Ordering::Relaxed) >= block_count {
                break;
            }
            let block = stage.next_block.0.fetch_add(1, Ordering::Relaxed);
            if block >= block_count {
                break;
            }
            let start = range_start + block * block_size;
            let end = (start + block_size).min(range_end);
            self.run_wide_block(op, start, end);
            stage.done_blocks.0.fetch_add(1, Ordering::Release);
        }
    }
}

/// Worker-0 coordinator driving one persistent solver session over pre-allocated `WorkStage`s.
struct StageDriver<'a, W: WideStageOps> {
    session: &'a SessionContext<'a, W>,
    slots: &'a [StageSlot],
    recovery_slots: &'a [StageSlot],
    work_stages: &'a [WorkStage],
    published: &'a CachePadded<AtomicUsize>,
    stage_idx: usize,
}

impl<W: WideStageOps> StageDriver<'_, W> {
    fn run_stage(&mut self, op: usize, range: Range<usize>, block_size: usize, block_count: usize) {
        if range.is_empty() {
            return;
        }
        if block_count <= 1 {
            self.session.run_wide_block(op, range.start, range.end);
            return;
        }
        let stage = &self.work_stages[self.stage_idx];
        stage.op.store(op, Ordering::Relaxed);
        stage.start.store(range.start, Ordering::Relaxed);
        stage.end.store(range.end, Ordering::Relaxed);
        stage.block_size.store(block_size, Ordering::Relaxed);
        stage.block_count.store(block_count, Ordering::Relaxed);
        stage.next_block.0.store(0, Ordering::Relaxed);
        stage.done_blocks.0.store(0, Ordering::Relaxed);
        self.stage_idx += 1;
        self.published.0.store(self.stage_idx, Ordering::Release);
        self.session.run_work_stage(stage);
        if stage.done_blocks.0.load(Ordering::Acquire) < block_count {
            let mut backoff = StageBackoff::new();
            while stage.done_blocks.0.load(Ordering::Acquire) < block_count {
                backoff.snooze();
            }
        }
    }

    fn run_scalar_slot(&mut self, op: usize, range: Range<usize>) {
        // SAFETY: scalar slots run exclusively on worker 0 between parallel stage barriers.
        let rows = unsafe { self.session.scalar.subslice_mut(range) };
        // SAFETY: all other workers are idle between barriers, so worker 0 owns `states` exclusively.
        let states = unsafe { self.session.states.subslice_mut(0..self.session.states.len()) };
        let mut recovered = false;
        for c in rows {
            match op {
                OP_WARM_START => contact::warm_start(c, states),
                OP_PUSH_REUSED | OP_PUSH_RECOMPUTE => contact::push(c, states, self.session.ctx),
                OP_RECOVER => recovered |= contact::recover_static_slop(c, states, self.session.ctx),
                OP_RELAX => contact::relax(c, states, self.session.ctx),
                OP_RESTITUTION => contact::restitution(c, states, self.session.ctx),
                _ => unreachable!(),
            }
        }
        if recovered {
            self.session.recover_changed.store(true, Ordering::Relaxed);
        }
    }

    fn run_contact_phase(&mut self, op: usize) {
        let slots = if op == OP_RECOVER {
            self.recovery_slots
        } else {
            self.slots
        };
        for slot in slots {
            if slot.scalar {
                self.run_scalar_slot(op, slot.range.clone());
            } else {
                self.run_stage(op, slot.range.clone(), slot.block_size, slot.block_count);
            }
        }
    }
}

/// Inputs for one persistent multi-worker solver session spanning Prepare through Store.
struct PersistentSessionArgs<'a, W: WideStageOps> {
    session: SessionContext<'a, W>,
    slots: &'a [StageSlot],
    recovery_slots: &'a [StageSlot],
    work_stages: &'a [WorkStage],
    joints: WorkerZeroMut<'a, JointSet>,
    joint_order: &'a [i32],
    math_sync: Option<&'a (dyn DetMath + Sync)>,
    group_count: usize,
    awake_count: usize,
    substeps: usize,
    initial_pose_is_identity: bool,
    recovery: bool,
    workers: usize,
}

/// Run Prepare, all substeps (velocity, joints, contacts, recovery, position, relax), restitution,
/// and wide impulse store inside a single `TaskExecutor::run_workers` session.
fn run_persistent_session<W: WideStageOps>(executor: &dyn TaskExecutor, args: &PersistentSessionArgs<'_, W>) {
    let (group_block_size, group_block_count, _) = if args.group_count == 0 {
        (0, 0, 1)
    } else {
        block_partition(args.group_count, MIN_WIDE_GROUP_RANGE, args.workers)
    };
    let (body_block_size, body_block_count, _) = if args.awake_count == 0 {
        (0, 0, 1)
    } else {
        block_partition_with_factor(
            args.awake_count,
            MIN_BODY_RANGE,
            args.workers,
            SOLVER_BLOCKS_PER_WORKER,
        )
    };
    let contact_only = args.joint_order.is_empty();
    let published = CachePadded(AtomicUsize::new(0));
    executor.run_workers(args.workers, &|worker| {
        if worker == 0 {
            let mut driver = StageDriver {
                session: &args.session,
                slots: args.slots,
                recovery_slots: args.recovery_slots,
                work_stages: args.work_stages,
                published: &published,
                stage_idx: 0,
            };
            let jctx = args.math_sync.map(|math| JointContext {
                h: args.session.ctx.h,
                inv_h: args.session.ctx.inv_h,
                enable_warm_starting: args.session.ctx.enable_warm_starting,
                math,
            });
            driver.run_stage(
                OP_PREPARE,
                0..args.group_count,
                group_block_size,
                group_block_count,
            );
            for substep in 0..args.substeps {
                driver.run_stage(
                    OP_INTEGRATE_VEL,
                    0..args.awake_count,
                    body_block_size,
                    body_block_count,
                );
                if !args.joint_order.is_empty() {
                    // SAFETY: worker 0 owns `joints` and `states` exclusively between stage barriers.
                    let states = unsafe { args.session.states.subslice_mut(0..args.session.states.len()) };
                    // SAFETY: worker 0 owns `joints` exclusively between stage barriers.
                    unsafe {
                        args.joints
                            .with_mut(|joints| joints.warm_start(args.joint_order, states));
                    }
                }
                driver.run_contact_phase(OP_WARM_START);
                let push_op = if contact_only
                    && if substep == 0 {
                        args.initial_pose_is_identity
                    } else {
                        RELAX_ITERATIONS > 0
                    } {
                    OP_PUSH_REUSED
                } else {
                    OP_PUSH_RECOMPUTE
                };
                for _ in 0..SOLVER_ITERATIONS {
                    if !args.joint_order.is_empty()
                        && let Some(ref jctx) = jctx
                    {
                        // SAFETY: worker 0 owns `joints` and `states` exclusively between stage barriers.
                        let states =
                            unsafe { args.session.states.subslice_mut(0..args.session.states.len()) };
                        // SAFETY: worker 0 owns `joints` exclusively between stage barriers.
                        unsafe {
                            args.joints
                                .with_mut(|joints| joints.solve(args.joint_order, states, jctx, true));
                        }
                    }
                    driver.run_contact_phase(push_op);
                }
                if args.recovery {
                    for _ in 0..contact::STATIC_SLOP_RECOVERY_PASSES {
                        args.session.recover_changed.store(false, Ordering::Relaxed);
                        driver.run_contact_phase(OP_RECOVER);
                        if !args.session.recover_changed.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                }
                driver.run_stage(
                    OP_INTEGRATE_POS,
                    0..args.awake_count,
                    body_block_size,
                    body_block_count,
                );
                for _ in 0..RELAX_ITERATIONS {
                    if !args.joint_order.is_empty()
                        && let Some(ref jctx) = jctx
                    {
                        // SAFETY: worker 0 owns `joints` and `states` exclusively between stage barriers.
                        let states =
                            unsafe { args.session.states.subslice_mut(0..args.session.states.len()) };
                        // SAFETY: worker 0 owns `joints` exclusively between stage barriers.
                        unsafe {
                            args.joints
                                .with_mut(|joints| joints.solve(args.joint_order, states, jctx, false));
                        }
                    }
                    driver.run_contact_phase(OP_RELAX);
                }
            }
            if args.session.restitution.load(Ordering::Relaxed) {
                for _ in 0..args.session.ctx.restitution_iterations {
                    driver.run_contact_phase(OP_RESTITUTION);
                }
            }
            driver.run_stage(OP_STORE, 0..args.group_count, group_block_size, group_block_count);
            published.0.store(STAGE_DONE, Ordering::Release);
        } else {
            let mut cursor = 0usize;
            let mut backoff = StageBackoff::new();
            loop {
                let avail = published.0.load(Ordering::Acquire);
                if avail == STAGE_DONE {
                    break;
                }
                if cursor >= avail {
                    backoff.snooze();
                    continue;
                }
                backoff.reset();
                // Jump to the latest active stage; earlier stages already completed before publish.
                let idx = avail - 1;
                args.session.run_work_stage(&args.work_stages[idx]);
                cursor = idx + 1;
            }
        }
    });
}

fn apply_contacts<W: WideStageOps>(
    stage: ContactStage,
    slots: &[StageSlot],
    scalar: &mut [ContactConstraint],
    wide: &mut WideGroups<W>,
    states: &mut [BodyState],
    ctx: &StepContext,
    execution: (&dyn TaskExecutor, usize),
) -> bool {
    let (executor, workers) = execution;
    if workers <= 1 {
        return apply_contacts_serial(stage, slots, scalar, wide, states, ctx);
    }
    let scalar = SyncSlice::from_slice(scalar);
    let wide = SyncWideGroups::from_groups(wide);
    let states = SyncSlice::from_slice(states);
    let changed = AtomicBool::new(false);
    for slot in slots {
        slot.next_block.0.store(0, Ordering::Relaxed);
        slot.done_blocks.0.store(0, Ordering::Relaxed);
    }
    let run_slot = |slot: &StageSlot| loop {
        if slot.next_block.0.load(Ordering::Relaxed) >= slot.block_count {
            break;
        }
        let block = slot.next_block.0.fetch_add(1, Ordering::Relaxed);
        if block >= slot.block_count {
            break;
        }
        let start = slot.range.start + block * slot.block_size;
        let end = (start + slot.block_size).min(slot.range.end);
        let mut recovered = false;
        if slot.scalar {
            // SAFETY: scalar stages contain one block and are separated from all wide stages by barriers.
            let rows = unsafe { scalar.subslice_mut(start..end) };
            // SAFETY: this serial stage is the only reader/writer of body states until its completion barrier.
            let states = unsafe { states.subslice_mut(0..states.len()) };
            for c in rows {
                match stage {
                    ContactStage::WarmStart => contact::warm_start(c, states),
                    ContactStage::Push { .. } => contact::push(c, states, ctx),
                    ContactStage::Recover => recovered |= contact::recover_static_slop(c, states, ctx),
                    ContactStage::Relax => contact::relax(c, states, ctx),
                    ContactStage::Restitution => contact::restitution(c, states, ctx),
                }
            }
        } else {
            // SAFETY: blocks partition this color's groups, and graph coloring gives disjoint dynamic bodies.
            let rows = unsafe {
                WideSlicesMut {
                    hot: wide.hot.subslice_mut(start..end),
                    friction: wide.friction.subslice_mut(start..end),
                    cold: wide.cold.subslice_mut(start..end),
                }
            };
            match stage {
                ContactStage::WarmStart => W::warm_start_range(
                    WideSlicesRef {
                        hot: rows.hot,
                        friction: rows.friction,
                        cold: rows.cold,
                    },
                    states,
                ),
                ContactStage::Push { reuse_separation } => W::push_range(rows, states, ctx, reuse_separation),
                ContactStage::Recover => recovered |= W::recover_range(rows, states, ctx),
                ContactStage::Relax => W::relax_range(rows, states, ctx),
                ContactStage::Restitution => W::restitution_range(rows, states, ctx),
            }
        }
        if recovered {
            changed.store(true, Ordering::Relaxed);
        }
        slot.done_blocks.0.fetch_add(1, Ordering::Release);
    };
    if !slots.is_empty() {
        let active = CachePadded(AtomicUsize::new(0));
        executor.run_workers(workers, &|worker| {
            if worker == 0 {
                for (index, slot) in slots.iter().enumerate() {
                    active.0.store(index, Ordering::Release);
                    run_slot(slot);
                    let mut backoff = StageBackoff::new();
                    while slot.done_blocks.0.load(Ordering::Acquire) < slot.block_count {
                        backoff.snooze();
                    }
                }
                active.0.store(STAGE_DONE, Ordering::Release);
            } else {
                let mut cursor = 0;
                let mut backoff = StageBackoff::new();
                loop {
                    let index = active.0.load(Ordering::Acquire);
                    if index == STAGE_DONE {
                        break;
                    }
                    if index < cursor {
                        backoff.snooze();
                        continue;
                    }
                    backoff.reset();
                    run_slot(&slots[index]);
                    cursor = index + 1;
                }
            }
        });
    }
    changed.load(Ordering::Relaxed)
}

/// One staged default-schedule pipeline; only the backend and contact stage executor vary.
fn solve_dispatch<W: WideScratchSlot>(
    world: &mut World,
    ctx: &StepContext,
    math: SolverMath<'_>,
    mut hook: Option<&mut dyn SubstepConstraintHook>,
    executor: &dyn TaskExecutor,
    workers: usize,
) -> SolveStats {
    let _span = tracing::trace_span!("phys_core.solve").entered();
    let mut scratch = core::mem::take(&mut world.solver_scratch);
    let awake_count = world.sets[AWAKE_SET as usize].bodies.len();
    scratch.states.clear();
    scratch.velocities.clear();
    scratch.states.reserve(awake_count);
    scratch.velocities.reserve(awake_count);
    let mut initial_pose_is_identity = true;
    for &id in &world.sets[AWAKE_SET as usize].bodies {
        let b = &world.bodies[id as usize];
        let state = scratch.support.body_state(b);
        initial_pose_is_identity &= state.dp == Vec3::ZERO && state.dq == Quaternion::IDENTITY;
        scratch.states.push(state);
        scratch.velocities.push(VelocityStep::prepare(
            b,
            id,
            ctx.h,
            ctx.gravity,
            &scratch.support.external,
        ));
    }
    world
        .joints
        .fill_stage_order(&mut scratch.joint_color_lists, &mut scratch.joint_order);
    let finish_joints = !scratch.joint_order.is_empty();
    scratch.joint_bodies.clear();
    if finish_joints {
        scratch
            .joint_bodies
            .extend(world.bodies.iter().map(|b| JointBody {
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
    world.joints.begin_step();
    if let Some(h) = hook.as_deref_mut() {
        h.prepare(world, ctx);
    }
    let (slots, recovery_slots, wide_rows, any_wide_recovery) =
        prepare_layout::<W>(world, &mut scratch, ctx, workers);
    let scalar_rows = scratch.scalar.len();
    let group_count = scratch.sources.len();
    scratch
        .joint_order
        .retain(|&id| world.joint_islands[id as usize].0 != NULL);
    let jctx = JointContext {
        h: ctx.h,
        inv_h: ctx.inv_h,
        enable_warm_starting: ctx.enable_warm_starting,
        math: math.as_dyn(),
    };
    world
        .joints
        .prepare_batch(&scratch.joint_order, &scratch.joint_bodies, &jctx);
    let recovery = !recovery_slots.is_empty();
    let capture = world.capture_wants_substeps();
    let substeps = if awake_count == 0 && hook.is_none() {
        0
    } else {
        ctx.substeps
    };
    let scalar_has_restitution = scratch.scalar.iter().any(ContactConstraint::has_restitution);
    let can_persist = workers > 1
        && hook.is_none()
        && !capture
        && (scratch.joint_order.is_empty() || math.as_sync().is_some());

    let mut workers = workers;
    if can_persist {
        let parallel_slots = slots.iter().filter(|s| !s.scalar && s.block_count > 1).count();
        let recovery_parallel_slots = recovery_slots
            .iter()
            .filter(|s| !s.scalar && s.block_count > 1)
            .count();
        let has_parallel_work = parallel_slots > 0
            || group_count > MIN_WIDE_GROUP_RANGE
            || (substeps > 0 && awake_count > MIN_BODY_RANGE);
        if has_parallel_work {
            let recovery_passes = if recovery {
                contact::STATIC_SLOP_RECOVERY_PASSES
            } else {
                0
            };
            let full_phases_per_substep = 1 + SOLVER_ITERATIONS + RELAX_ITERATIONS;
            let max_stages = 1
                + substeps
                    * (2 + full_phases_per_substep * parallel_slots
                        + recovery_passes * recovery_parallel_slots)
                + ctx.restitution_iterations * parallel_slots
                + 1;
            scratch.work_stages.resize_with(max_stages, WorkStage::default);
            let wide = W::wide_groups_mut(&mut scratch.wide);
            wide.resize(group_count);
            let args = PersistentSessionArgs {
                session: SessionContext {
                    bodies: &world.bodies,
                    awake_bodies: &world.sets[AWAKE_SET as usize].bodies,
                    velocities: &scratch.velocities,
                    sources: &scratch.sources,
                    scalar: SyncSlice::from_slice(&mut scratch.scalar),
                    wide: SyncWideGroups::from_groups(wide),
                    states: SyncSlice::from_slice(&mut scratch.states),
                    contacts: SyncSlice::from_slice(&mut world.contacts),
                    ctx,
                    restitution: AtomicBool::new(scalar_has_restitution),
                    recover_changed: AtomicBool::new(false),
                },
                slots: &slots,
                recovery_slots: &recovery_slots,
                work_stages: &scratch.work_stages,
                joints: WorkerZeroMut::new(&mut world.joints),
                joint_order: &scratch.joint_order,
                math_sync: math.as_sync(),
                initial_pose_is_identity,
                group_count,
                awake_count,
                substeps,
                recovery,
                workers,
            };
            {
                let _span = tracing::trace_span!("phys_core.solve_substeps").entered();
                run_persistent_session(executor, &args);
            }
            for c in &scratch.scalar {
                if contact::store(c, &mut world.contacts, -world.def.hit_event_threshold) {
                    world.hit_candidates.push(c.contact_id);
                }
            }
            if finish_joints {
                world.joints.finish_step();
            }
            let stats = SolveStats {
                constraints: scalar_rows + wide_rows + scratch.joint_order.len(),
                overflow_constraints: world.graph.colors[OVERFLOW_INDEX].contacts.len(),
                awake_bodies: awake_count,
                wide_rows,
                scalar_rows,
                held_islands: scratch.support.held_islands,
            };
            scratch.stages = slots;
            scratch.recovery_stages = recovery_slots;
            world.solver_scratch = scratch;
            return stats;
        }
        workers = 1;
    }

    let wide = W::wide_groups_mut(&mut scratch.wide);
    wide.resize(group_count);
    let mut any_restitution = scalar_has_restitution;
    {
        let _span = tracing::trace_span!("phys_core.prepare").entered();
        let groups = SyncWideGroups::from_groups(wide);
        let states = SyncSlice::from_slice(&mut scratch.states);
        let restitution = AtomicBool::new(false);
        let prepare = |start, end, _| {
            // SAFETY: the prepare ranges partition groups and only read bodies, contacts and states.
            let range = unsafe {
                WideSlicesMut {
                    hot: groups.hot.subslice_mut(start..end),
                    friction: groups.friction.subslice_mut(start..end),
                    cold: groups.cold.subslice_mut(start..end),
                }
            };
            if W::prepare_range(
                range,
                &scratch.sources[start..end],
                &world.bodies,
                &world.contacts,
                states,
                ctx,
            ) {
                restitution.store(true, Ordering::Relaxed);
            }
        };
        if workers > 1 {
            executor.parallel_for(group_count, MIN_WIDE_GROUP_RANGE, workers, &prepare);
        } else {
            prepare(0, group_count, 0);
        }
        any_restitution |= restitution.load(Ordering::Relaxed);
    }
    debug_assert_eq!(any_wide_recovery, wide.hot.iter().any(ContactHotW::any_recovery));
    // Hooks and joints have mutable state views. Across contact-only substeps the last relax
    // and the next push see exactly the same position and rotation deltas.
    let contact_only = hook.is_none() && scratch.joint_order.is_empty();
    let substep_span = tracing::trace_span!("phys_core.solve_substeps").entered();
    for substep in 0..substeps {
        for (velocity, state) in scratch.velocities.iter().zip(&mut scratch.states) {
            if let Some(velocity) = velocity {
                velocity.apply(state, &world.bodies, ctx.h);
            }
        }
        world.joints.warm_start(&scratch.joint_order, &mut scratch.states);
        apply_contacts(
            ContactStage::WarmStart,
            &slots,
            &mut scratch.scalar,
            wide,
            &mut scratch.states,
            ctx,
            (executor, workers),
        );
        if let Some(h) = hook.as_deref_mut() {
            h.warm_start(world, &mut scratch.states);
            h.pre_solve_substep(world, &mut scratch.states, ctx);
        }
        for _ in 0..SOLVER_ITERATIONS {
            world
                .joints
                .solve(&scratch.joint_order, &mut scratch.states, &jctx, true);
            if let Some(h) = hook.as_deref_mut() {
                h.solve(world, &mut scratch.states, ctx, true);
            }
            apply_contacts(
                ContactStage::Push {
                    reuse_separation: contact_only
                        && if substep == 0 {
                            initial_pose_is_identity
                        } else {
                            RELAX_ITERATIONS > 0
                        },
                },
                &slots,
                &mut scratch.scalar,
                wide,
                &mut scratch.states,
                ctx,
                (executor, workers),
            );
        }
        if recovery {
            for _ in 0..contact::STATIC_SLOP_RECOVERY_PASSES {
                if !apply_contacts(
                    ContactStage::Recover,
                    &recovery_slots,
                    &mut scratch.scalar,
                    wide,
                    &mut scratch.states,
                    ctx,
                    (executor, workers),
                ) {
                    break;
                }
            }
        }
        integrate_positions_range(
            &world.bodies,
            &world.sets[AWAKE_SET as usize].bodies,
            &mut scratch.states,
            0,
            ctx,
        );
        for _ in 0..RELAX_ITERATIONS {
            world
                .joints
                .solve(&scratch.joint_order, &mut scratch.states, &jctx, false);
            if let Some(h) = hook.as_deref_mut() {
                h.solve(world, &mut scratch.states, ctx, false);
            }
            apply_contacts(
                ContactStage::Relax,
                &slots,
                &mut scratch.scalar,
                wide,
                &mut scratch.states,
                ctx,
                (executor, workers),
            );
        }
        if let Some(h) = hook.as_deref_mut() {
            h.post_solve_substep(world, &mut scratch.states, ctx);
        }
        if capture {
            world.capture_substep(
                &scratch.states,
                u32::try_from(substep).unwrap_or(u32::MAX),
                ctx.dt,
            );
        }
    }
    drop(substep_span);
    if any_restitution {
        for _ in 0..ctx.restitution_iterations {
            apply_contacts(
                ContactStage::Restitution,
                &slots,
                &mut scratch.scalar,
                wide,
                &mut scratch.states,
                ctx,
                (executor, workers),
            );
        }
    }
    for c in &scratch.scalar {
        if contact::store(c, &mut world.contacts, -world.def.hit_event_threshold) {
            world.hit_candidates.push(c.contact_id);
        }
    }
    let contacts = SyncSlice::from_slice(&mut world.contacts);
    let store = |start, end, _| {
        W::store_range(
            WideSlicesRef {
                hot: &wide.hot[start..end],
                friction: &wide.friction[start..end],
                cold: &wide.cold[start..end],
            },
            &scratch.sources[start..end],
            contacts,
        );
    };
    if workers > 1 {
        executor.parallel_for(wide.len(), MIN_WIDE_GROUP_RANGE, workers, &store);
    } else {
        store(0, wide.len(), 0);
    }
    if finish_joints {
        world.joints.finish_step();
    }
    let stats = SolveStats {
        constraints: scalar_rows + wide_rows + scratch.joint_order.len(),
        overflow_constraints: world.graph.colors[OVERFLOW_INDEX].contacts.len(),
        awake_bodies: awake_count,
        wide_rows,
        scalar_rows,
        held_islands: scratch.support.held_islands,
    };
    scratch.stages = slots;
    scratch.recovery_stages = recovery_slots;
    world.solver_scratch = scratch;
    stats
}

#[cfg(test)]
mod tests {
    use crate::{World, WorldDef};

    #[test]
    fn empty_world_step_does_not_allocate_row_class_buckets() {
        let mut world = World::new(WorldDef::default());
        for _ in 0..10 {
            world.step(1.0 / 60.0);
        }
        assert_eq!(world.solver_scratch.classes.capacity(), 0);
    }
}
