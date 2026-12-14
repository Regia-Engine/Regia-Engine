// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/solver.c, src/wide4.c and src/wide8.c, MIT licence.
//! Wide SIMD backend dispatch and stage-synchronized multi-threaded solver execution.
//!
//! In [`crate::Mode::Fast`], colored contacts (`0..OVERFLOW_INDEX`) execute through the canonical
//! wide kernel, while overflow contacts stay on the scalar overflow solver
//! (`crate::solver::contact`).

#![allow(unsafe_code)] // Runtime AVX2 target_feature entry points and disjoint parallel slice views.

use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::body::{Body, NULL};
use crate::constants::{OVERFLOW_INDEX, RELAX_ITERATIONS, SOLVER_ITERATIONS};
use crate::contact::Contact;
use crate::contact::sim::SIM_ENABLE_HIT_EVENT;
use crate::graph::GraphColor;
use crate::island::AWAKE_SET;
use crate::linalg::{Quaternion, Vec3};
use crate::solver::contact::{self, ContactConstraint};
use crate::solver::sync_buf::SyncSlice;
use crate::solver::tasks::{MAX_WORKERS, TaskExecutor, block_partition_with_factor};
use crate::solver::wide::contact::{
    ContactConstraintW, prepare_group, push_slice, relax_slice, restitution_slice, store_group,
    warm_start_slice,
};
use crate::solver::wide::lanes::{MAX_SIMD_WIDTH, ScalarW4, ScalarW8, SimdWide, SimdWidth};
// det-scan: allow(arch_cfg): runtime AVX2 probe only used on x86_64
#[cfg(target_arch = "x86_64")]
use crate::solver::wide::lanes::is_avx2_available;
use crate::solver::{
    BODY_STATE_DYNAMIC, BodyState, SolveStats, StepContext, integrate_positions_range,
    integrate_velocities_range,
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

const MIN_BODY_RANGE: usize = 128;
const MIN_WIDE_GROUP_RANGE: usize = 16;
const SOLVER_BLOCKS_PER_WORKER: usize = 4;
const STAGE_DONE: usize = usize::MAX;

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

/// Backend-typed reusable wide-constraint buffer kept on `World` across steps to avoid per-step
/// multi-megabyte heap allocations and page faults.
#[derive(Default)]
enum WideScratch {
    #[default]
    Empty,
    Scalar4(Vec<ContactConstraintW<ScalarW4>>),
    Scalar8(Vec<ContactConstraintW<ScalarW8>>),
    // det-scan: allow(arch_cfg): SSE2 scratch slot on x86_64
    #[cfg(target_arch = "x86_64")]
    Sse2(Vec<ContactConstraintW<Sse2W4>>),
    // det-scan: allow(arch_cfg): AVX2 scratch slot on x86_64
    #[cfg(target_arch = "x86_64")]
    Avx2(Vec<ContactConstraintW<Avx2W8>>),
    // det-scan: allow(arch_cfg): NEON scratch slot on aarch64
    #[cfg(target_arch = "aarch64")]
    Neon(Vec<ContactConstraintW<NeonW4>>),
}

/// Reusable solver scratch buffers owned by [`World`] (excluded from hashing and snapshots).
#[derive(Default)]
pub(crate) struct SolverScratch {
    pub states: Vec<BodyState>,
    overflow: Vec<ContactConstraint>,
    sources: Vec<(u8, u32)>,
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
    fn wide_vec_mut(scratch: &mut WideScratch) -> &mut Vec<ContactConstraintW<Self>>;
}

impl WideScratchSlot for ScalarW4 {
    fn wide_vec_mut(scratch: &mut WideScratch) -> &mut Vec<ContactConstraintW<Self>> {
        if !matches!(scratch, WideScratch::Scalar4(_)) {
            *scratch = WideScratch::Scalar4(Vec::new());
        }
        match scratch {
            WideScratch::Scalar4(v) => v,
            _ => unreachable!(),
        }
    }
}

impl WideScratchSlot for ScalarW8 {
    fn wide_vec_mut(scratch: &mut WideScratch) -> &mut Vec<ContactConstraintW<Self>> {
        if !matches!(scratch, WideScratch::Scalar8(_)) {
            *scratch = WideScratch::Scalar8(Vec::new());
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
    fn wide_vec_mut(scratch: &mut WideScratch) -> &mut Vec<ContactConstraintW<Self>> {
        if !matches!(scratch, WideScratch::Sse2(_)) {
            *scratch = WideScratch::Sse2(Vec::new());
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
    fn wide_vec_mut(scratch: &mut WideScratch) -> &mut Vec<ContactConstraintW<Self>> {
        if !matches!(scratch, WideScratch::Avx2(_)) {
            *scratch = WideScratch::Avx2(Vec::new());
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
    fn wide_vec_mut(scratch: &mut WideScratch) -> &mut Vec<ContactConstraintW<Self>> {
        if !matches!(scratch, WideScratch::Neon(_)) {
            *scratch = WideScratch::Neon(Vec::new());
        }
        match scratch {
            WideScratch::Neon(v) => v,
            _ => unreachable!(),
        }
    }
}

/// Per-backend stage entry points.
///
/// Implementing each stage hook per backend lets `Avx2W8` wrap its loops in
/// `#[target_feature(enable = "avx2")]` so LLVM emits pure 256-bit YMM code even when invoked from
/// worker-thread closures.
trait WideStageOps: SimdWide {
    fn prepare_range(
        groups: &mut [ContactConstraintW<Self>],
        sources: &[(u8, u32)],
        graph_colors: &[GraphColor],
        bodies: &[Body],
        contacts: &[Contact],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) -> bool {
        let lanes = Self::LANES;
        let mut any_restitution = false;
        for (slot, &(color_idx, local_group)) in groups.iter_mut().zip(sources.iter()) {
            let ids_slice = &graph_colors[color_idx as usize].contacts;
            let base = (local_group as usize) * lanes;
            let mut ids = [NULL; MAX_SIMD_WIDTH];
            for (lane, dst) in ids.iter_mut().take(lanes).enumerate() {
                if base + lane < ids_slice.len() {
                    *dst = ids_slice[base + lane];
                }
            }
            if prepare_group::<Self>(slot, &ids, bodies, contacts, states, ctx) {
                any_restitution = true;
            }
        }
        any_restitution
    }

    fn warm_start_range(groups: &[ContactConstraintW<Self>], states: SyncSlice<'_, BodyState>) {
        warm_start_slice::<Self>(groups, states);
    }

    fn push_range(
        groups: &mut [ContactConstraintW<Self>],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) {
        push_slice::<Self>(groups, states, ctx);
    }

    fn relax_range(
        groups: &mut [ContactConstraintW<Self>],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) {
        relax_slice::<Self>(groups, states, ctx);
    }

    fn restitution_range(
        groups: &mut [ContactConstraintW<Self>],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) {
        restitution_slice::<Self>(groups, states, ctx);
    }

    fn store_range(groups: &[ContactConstraintW<Self>], contacts: SyncSlice<'_, Contact>) {
        for g in groups {
            store_group::<Self>(g, contacts);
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
    // SAFETY: `solve_fast` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn prepare_avx2(
        groups: &mut [ContactConstraintW<Avx2W8>],
        sources: &[(u8, u32)],
        graph_colors: &[GraphColor],
        bodies: &[Body],
        contacts: &[Contact],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) -> bool {
        let mut any_restitution = false;
        for (slot, &(color_idx, local_group)) in groups.iter_mut().zip(sources.iter()) {
            let ids_slice = &graph_colors[color_idx as usize].contacts;
            let base = (local_group as usize) * 8;
            let mut ids = [NULL; MAX_SIMD_WIDTH];
            for (lane, dst) in ids.iter_mut().enumerate() {
                if base + lane < ids_slice.len() {
                    *dst = ids_slice[base + lane];
                }
            }
            if prepare_group::<Avx2W8>(slot, &ids, bodies, contacts, states, ctx) {
                any_restitution = true;
            }
        }
        any_restitution
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_fast` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn warm_start_avx2(groups: &[ContactConstraintW<Avx2W8>], states: SyncSlice<'_, BodyState>) {
        warm_start_slice::<Avx2W8>(groups, states);
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_fast` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn push_avx2(
        groups: &mut [ContactConstraintW<Avx2W8>],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) {
        push_slice::<Avx2W8>(groups, states, ctx);
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_fast` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn relax_avx2(
        groups: &mut [ContactConstraintW<Avx2W8>],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) {
        relax_slice::<Avx2W8>(groups, states, ctx);
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_fast` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn restitution_avx2(
        groups: &mut [ContactConstraintW<Avx2W8>],
        states: SyncSlice<'_, BodyState>,
        ctx: &StepContext,
    ) {
        restitution_slice::<Avx2W8>(groups, states, ctx);
    }

    #[target_feature(enable = "avx2")]
    // SAFETY: `solve_fast` instantiates `Avx2W8` only when `is_avx2_available()` is true.
    unsafe fn store_avx2(groups: &[ContactConstraintW<Avx2W8>], contacts: SyncSlice<'_, Contact>) {
        for g in groups {
            store_group::<Avx2W8>(g, contacts);
        }
    }

    impl WideStageOps for Avx2W8 {
        fn prepare_range(
            groups: &mut [ContactConstraintW<Self>],
            sources: &[(u8, u32)],
            graph_colors: &[GraphColor],
            bodies: &[Body],
            contacts: &[Contact],
            states: SyncSlice<'_, BodyState>,
            ctx: &StepContext,
        ) -> bool {
            // SAFETY: `solve_fast` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { prepare_avx2(groups, sources, graph_colors, bodies, contacts, states, ctx) }
        }

        fn warm_start_range(groups: &[ContactConstraintW<Self>], states: SyncSlice<'_, BodyState>) {
            // SAFETY: `solve_fast` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { warm_start_avx2(groups, states) }
        }

        fn push_range(
            groups: &mut [ContactConstraintW<Self>],
            states: SyncSlice<'_, BodyState>,
            ctx: &StepContext,
        ) {
            // SAFETY: `solve_fast` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { push_avx2(groups, states, ctx) }
        }

        fn relax_range(
            groups: &mut [ContactConstraintW<Self>],
            states: SyncSlice<'_, BodyState>,
            ctx: &StepContext,
        ) {
            // SAFETY: `solve_fast` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { relax_avx2(groups, states, ctx) }
        }

        fn restitution_range(
            groups: &mut [ContactConstraintW<Self>],
            states: SyncSlice<'_, BodyState>,
            ctx: &StepContext,
        ) {
            // SAFETY: `solve_fast` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { restitution_avx2(groups, states, ctx) }
        }

        fn store_range(groups: &[ContactConstraintW<Self>], contacts: SyncSlice<'_, Contact>) {
            // SAFETY: `solve_fast` only instantiates `Avx2W8` when `is_avx2_available()` is true.
            unsafe { store_avx2(groups, contacts) }
        }
    }
}

/// Whether a [`crate::Mode::Fast`] step can run on the wide solver: no solver schedule request, no
/// joints (the wide stages carry no joint solve), no contact with hit events enabled (the wide store
/// does not record approach speeds) and every touching contact holds exactly one manifold (a wide lane carries one
/// manifold; multi-manifold mesh and height-field contacts go through the scalar reference solver),
/// and no body has motion locks (only the scalar solver masks per-axis inverse mass and inertia).
/// Depends on world content only, never on the execution settings.
pub(crate) fn wide_eligible(world: &World) -> bool {
    // Priority bands and per-island substep multipliers reorder and split the solve, which only the
    // scalar reference solver implements, so a world with any schedule request stays scalar.
    world.schedule.is_default()
        && world.joints.joints.is_empty()
        && world.bodies.iter().all(|b| b.motion_locks.is_empty())
        && world.graph.colors.iter().all(|color| {
            color.contacts.iter().all(|&id| {
                let sim = &world.contacts[id as usize].sim;
                sim.manifold_count == 1 && sim.flags & SIM_ENABLE_HIT_EVENT == 0
            })
        })
}

/// Solve contacts in [`crate::Mode::Fast`]: dispatches the selected SIMD backend and runs across
/// `world.exec.worker_count` workers on `executor` when `worker_count > 1`. Writes awake body
/// states into `world.solver_scratch.states`.
pub(crate) fn solve_fast(world: &mut World, ctx: &StepContext, executor: &dyn TaskExecutor) -> SolveStats {
    let workers = world
        .exec
        .worker_count
        .clamp(1, executor.max_concurrency().clamp(1, MAX_WORKERS));
    match world.exec.simd_width {
        SimdWidth::Scalar4 => solve_dispatch::<ScalarW4>(world, ctx, executor, workers),
        SimdWidth::Scalar8 => solve_dispatch::<ScalarW8>(world, ctx, executor, workers),
        SimdWidth::W4 => {
            // det-scan: allow(arch_cfg): platform seam selects SSE2 on x86_64
            #[cfg(target_arch = "x86_64")]
            {
                solve_dispatch::<Sse2W4>(world, ctx, executor, workers)
            }
            // det-scan: allow(arch_cfg): platform seam selects NEON on aarch64
            #[cfg(target_arch = "aarch64")]
            {
                solve_dispatch::<NeonW4>(world, ctx, executor, workers)
            }
            // det-scan: allow(arch_cfg): platform seam scalar fallback on other targets
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                solve_dispatch::<ScalarW4>(world, ctx, executor, workers)
            }
        }
        SimdWidth::W8 => {
            // det-scan: allow(arch_cfg): platform seam selects runtime AVX2 on x86_64
            #[cfg(target_arch = "x86_64")]
            {
                if is_avx2_available() {
                    solve_dispatch::<Avx2W8>(world, ctx, executor, workers)
                } else {
                    solve_dispatch::<ScalarW8>(world, ctx, executor, workers)
                }
            }
            // det-scan: allow(arch_cfg): non-x86_64 fallback for 8-wide mode
            #[cfg(not(target_arch = "x86_64"))]
            {
                solve_dispatch::<ScalarW8>(world, ctx, executor, workers)
            }
        }
        SimdWidth::Auto => {
            // det-scan: allow(arch_cfg): platform seam selects runtime AVX2 or SSE2 on x86_64
            #[cfg(target_arch = "x86_64")]
            {
                if is_avx2_available() {
                    solve_dispatch::<Avx2W8>(world, ctx, executor, workers)
                } else {
                    solve_dispatch::<Sse2W4>(world, ctx, executor, workers)
                }
            }
            // det-scan: allow(arch_cfg): platform seam selects NEON on aarch64
            #[cfg(target_arch = "aarch64")]
            {
                solve_dispatch::<NeonW4>(world, ctx, executor, workers)
            }
            // det-scan: allow(arch_cfg): platform seam scalar fallback on other targets
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                solve_dispatch::<ScalarW4>(world, ctx, executor, workers)
            }
        }
    }
}

fn solve_dispatch<W: WideScratchSlot>(
    world: &mut World,
    ctx: &StepContext,
    executor: &dyn TaskExecutor,
    workers: usize,
) -> SolveStats {
    if workers <= 1 {
        solve_serial::<W>(world, ctx)
    } else {
        solve_parallel::<W>(world, ctx, executor, workers)
    }
}

fn init_body_states_range(bodies: &[Body], awake_bodies: &[i32], states: &mut [BodyState], start: usize) {
    let len = states.len();
    for (state, &id) in states.iter_mut().zip(awake_bodies[start..start + len].iter()) {
        let b = &bodies[id as usize];
        *state = BodyState {
            v: b.linear_velocity,
            pad0: 0.0,
            w: b.angular_velocity,
            pad1: 0.0,
            dp: Vec3::ZERO,
            flags: if b.is_dynamic() { BODY_STATE_DYNAMIC } else { 0 },
            dq: Quaternion::IDENTITY,
        };
    }
}

struct WideLayout {
    color_ranges: [Range<usize>; OVERFLOW_INDEX],
    total_colored_contacts: usize,
}

fn fill_wide_layout(graph_colors: &[GraphColor], lanes: usize, sources: &mut Vec<(u8, u32)>) -> WideLayout {
    let mut color_ranges: [Range<usize>; OVERFLOW_INDEX] = core::array::from_fn(|_| 0..0);
    let mut total_groups = 0usize;
    let mut total_colored_contacts = 0usize;
    for (c, range) in color_ranges.iter_mut().enumerate() {
        let count = graph_colors[c].contacts.len();
        total_colored_contacts += count;
        let groups = count.div_ceil(lanes);
        *range = total_groups..total_groups + groups;
        total_groups += groups;
    }
    sources.clear();
    sources.reserve(total_groups);
    for (c, range) in color_ranges.iter().enumerate() {
        for local_group in 0..(range.end - range.start) {
            sources.push((c as u8, local_group as u32));
        }
    }
    WideLayout {
        color_ranges,
        total_colored_contacts,
    }
}

/// Resize `v` to `len` without zeroing existing initialized elements when shrinking or keeping length.
#[inline]
fn resize_scratch<T: Clone>(v: &mut Vec<T>, len: usize, fill: T) {
    if v.len() < len {
        v.resize(len, fill);
    } else {
        v.truncate(len);
    }
}

/// Single-threaded canonical wide solver (`Mode::Fast` with one worker).
fn solve_serial<W: WideScratchSlot>(world: &mut World, ctx: &StepContext) -> SolveStats {
    let _span = tracing::trace_span!("phys_core.solve").entered();
    let bodies = &world.bodies;
    let awake_bodies = &world.sets[AWAKE_SET as usize].bodies;
    let graph_colors = &world.graph.colors;
    let contacts = &mut world.contacts;
    let scratch = &mut world.solver_scratch;

    let awake_count = awake_bodies.len();
    resize_scratch(&mut scratch.states, awake_count, BodyState::IDENTITY);
    let states = &mut scratch.states;
    init_body_states_range(bodies, awake_bodies, states, 0);

    let layout = fill_wide_layout(graph_colors, W::LANES, &mut scratch.sources);
    let overflow_ids = &graph_colors[OVERFLOW_INDEX].contacts;
    let overflow_count = overflow_ids.len();
    let wide_count = scratch.sources.len();

    let overflow_constraints = &mut scratch.overflow;
    overflow_constraints.clear();
    overflow_constraints.reserve(overflow_count);
    let wide_constraints = W::wide_vec_mut(&mut scratch.wide);
    resize_scratch(wide_constraints, wide_count, ContactConstraintW::zero());
    let mut any_restitution = false;

    {
        let _span = tracing::trace_span!("phys_core.prepare").entered();
        for &id in overflow_ids {
            let c = contact::prepare_from(bodies, contacts, states, id, 0, ctx);
            if c.restitution > 0.0 {
                any_restitution = true;
            }
            overflow_constraints.push(c);
        }
        let states_sync = SyncSlice::from_slice(states);
        if W::prepare_range(
            wide_constraints,
            &scratch.sources,
            graph_colors,
            bodies,
            contacts,
            states_sync,
            ctx,
        ) {
            any_restitution = true;
        }
    }

    for _ in 0..ctx.substeps {
        integrate_velocities_range(bodies, awake_bodies, states, 0, ctx);

        for c in overflow_constraints.iter() {
            contact::warm_start(c, states);
        }
        {
            let states_sync = SyncSlice::from_slice(states);
            for range in &layout.color_ranges {
                if !range.is_empty() {
                    W::warm_start_range(&wide_constraints[range.clone()], states_sync);
                }
            }
        }

        for _ in 0..SOLVER_ITERATIONS {
            for c in overflow_constraints.iter_mut() {
                contact::push(c, states, ctx);
            }
            let states_sync = SyncSlice::from_slice(states);
            for range in &layout.color_ranges {
                if !range.is_empty() {
                    W::push_range(&mut wide_constraints[range.clone()], states_sync, ctx);
                }
            }
        }

        integrate_positions_range(bodies, awake_bodies, states, 0, ctx);

        for _ in 0..RELAX_ITERATIONS {
            for c in overflow_constraints.iter_mut() {
                contact::relax(c, states, ctx);
            }
            let states_sync = SyncSlice::from_slice(states);
            for range in &layout.color_ranges {
                if !range.is_empty() {
                    W::relax_range(&mut wide_constraints[range.clone()], states_sync, ctx);
                }
            }
        }
    }

    if ctx.restitution_iterations > 0 && any_restitution {
        for _ in 0..ctx.restitution_iterations {
            for c in overflow_constraints.iter_mut() {
                contact::restitution(c, states, ctx);
            }
            let states_sync = SyncSlice::from_slice(states);
            for range in &layout.color_ranges {
                if !range.is_empty() {
                    W::restitution_range(&mut wide_constraints[range.clone()], states_sync, ctx);
                }
            }
        }
    }

    for c in overflow_constraints.iter() {
        // Wide-eligible worlds carry no hit-event contacts (see `wide_eligible`), so the hit flag is
        // always false here.
        let _ = contact::store(c, contacts, f32::NEG_INFINITY);
    }
    let contacts_sync = SyncSlice::from_slice(contacts);
    W::store_range(wide_constraints, contacts_sync);

    let stats = SolveStats {
        constraints: overflow_count + layout.total_colored_contacts,
        overflow_constraints: overflow_count,
        awake_bodies: awake_count,
    };
    debug_assert!(overflow_constraints.iter().all(|c| c.dynamic_a || c.dynamic_b));
    stats
}

#[derive(Clone, Copy)]
enum StageKind {
    InitBodyStates,
    PrepareOverflow,
    PrepareWide,
    IntegrateVelocities,
    WarmStartOverflow,
    WarmStartColor(usize),
    PushOverflow,
    PushColor(usize),
    IntegratePositions,
    RelaxOverflow,
    RelaxColor(usize),
    RestitutionOverflow,
    RestitutionColor(usize),
    StoreOverflow,
    StoreWide,
}

struct StageSlot {
    kind: StageKind,
    item_count: usize,
    block_size: usize,
    block_count: usize,
    needs_restitution: bool,
    next_block: CachePadded<AtomicUsize>,
    done_blocks: CachePadded<AtomicUsize>,
}

impl StageSlot {
    fn serial(kind: StageKind, needs_restitution: bool) -> Self {
        Self {
            kind,
            item_count: 1,
            block_size: 1,
            block_count: 1,
            needs_restitution,
            next_block: CachePadded(AtomicUsize::new(0)),
            done_blocks: CachePadded(AtomicUsize::new(0)),
        }
    }

    fn parallel(
        kind: StageKind,
        item_count: usize,
        min_range: usize,
        workers: usize,
        needs_restitution: bool,
    ) -> Self {
        let (block_size, block_count, _) =
            block_partition_with_factor(item_count, min_range, workers, SOLVER_BLOCKS_PER_WORKER);
        Self {
            kind,
            item_count,
            block_size,
            block_count,
            needs_restitution,
            next_block: CachePadded(AtomicUsize::new(0)),
            done_blocks: CachePadded(AtomicUsize::new(0)),
        }
    }
}

/// Multi-threaded stage-synchronized wide solver (Box3D's `b3SolverTask` model).
///
/// Launches ONE `executor.run_workers` session per step; worker 0 advances the stage schedule while
/// all workers pull blocks atomically within each stage. Because every color's contacts touch
/// disjoint dynamic bodies and overflow runs serially, results are bit-identical for any worker
/// count and identical to `solve_serial`.
fn solve_parallel<W: WideScratchSlot>(
    world: &mut World,
    ctx: &StepContext,
    executor: &dyn TaskExecutor,
    workers: usize,
) -> SolveStats {
    let _span = tracing::trace_span!("phys_core.solve").entered();
    let bodies = &world.bodies;
    let awake_bodies = &world.sets[AWAKE_SET as usize].bodies;
    let graph_colors = &world.graph.colors;
    let contacts = &mut world.contacts;
    let scratch = &mut world.solver_scratch;

    let awake_count = awake_bodies.len();
    let layout = fill_wide_layout(graph_colors, W::LANES, &mut scratch.sources);
    let overflow_ids = &graph_colors[OVERFLOW_INDEX].contacts;
    let overflow_count = overflow_ids.len();
    let wide_count = scratch.sources.len();

    if awake_count == 0 && overflow_count == 0 && wide_count == 0 {
        scratch.states.clear();
        return SolveStats::default();
    }

    resize_scratch(&mut scratch.states, awake_count, BodyState::IDENTITY);
    let states = &mut scratch.states;
    let overflow_constraints = &mut scratch.overflow;
    overflow_constraints.clear();
    overflow_constraints.reserve(overflow_count);
    let wide_constraints = W::wide_vec_mut(&mut scratch.wide);
    resize_scratch(wide_constraints, wide_count, ContactConstraintW::zero());
    let sources = &scratch.sources;

    let mut stages: Vec<StageSlot> = Vec::with_capacity(128);
    if awake_count > 0 {
        stages.push(StageSlot::parallel(
            StageKind::InitBodyStates,
            awake_count,
            MIN_BODY_RANGE,
            workers,
            false,
        ));
    }
    if overflow_count > 0 {
        stages.push(StageSlot::serial(StageKind::PrepareOverflow, false));
    }
    if wide_count > 0 {
        stages.push(StageSlot::parallel(
            StageKind::PrepareWide,
            wide_count,
            MIN_WIDE_GROUP_RANGE,
            workers,
            false,
        ));
    }

    for _ in 0..ctx.substeps {
        if awake_count > 0 {
            stages.push(StageSlot::parallel(
                StageKind::IntegrateVelocities,
                awake_count,
                MIN_BODY_RANGE,
                workers,
                false,
            ));
        }
        if overflow_count > 0 {
            stages.push(StageSlot::serial(StageKind::WarmStartOverflow, false));
        }
        for (c, range) in layout.color_ranges.iter().enumerate() {
            let count = range.end - range.start;
            if count > 0 {
                stages.push(StageSlot::parallel(
                    StageKind::WarmStartColor(c),
                    count,
                    MIN_WIDE_GROUP_RANGE,
                    workers,
                    false,
                ));
            }
        }
        for _ in 0..SOLVER_ITERATIONS {
            if overflow_count > 0 {
                stages.push(StageSlot::serial(StageKind::PushOverflow, false));
            }
            for (c, range) in layout.color_ranges.iter().enumerate() {
                let count = range.end - range.start;
                if count > 0 {
                    stages.push(StageSlot::parallel(
                        StageKind::PushColor(c),
                        count,
                        MIN_WIDE_GROUP_RANGE,
                        workers,
                        false,
                    ));
                }
            }
        }
        if awake_count > 0 {
            stages.push(StageSlot::parallel(
                StageKind::IntegratePositions,
                awake_count,
                MIN_BODY_RANGE,
                workers,
                false,
            ));
        }
        for _ in 0..RELAX_ITERATIONS {
            if overflow_count > 0 {
                stages.push(StageSlot::serial(StageKind::RelaxOverflow, false));
            }
            for (c, range) in layout.color_ranges.iter().enumerate() {
                let count = range.end - range.start;
                if count > 0 {
                    stages.push(StageSlot::parallel(
                        StageKind::RelaxColor(c),
                        count,
                        MIN_WIDE_GROUP_RANGE,
                        workers,
                        false,
                    ));
                }
            }
        }
    }

    if ctx.restitution_iterations > 0 {
        for _ in 0..ctx.restitution_iterations {
            if overflow_count > 0 {
                stages.push(StageSlot::serial(StageKind::RestitutionOverflow, true));
            }
            for (c, range) in layout.color_ranges.iter().enumerate() {
                let count = range.end - range.start;
                if count > 0 {
                    stages.push(StageSlot::parallel(
                        StageKind::RestitutionColor(c),
                        count,
                        MIN_WIDE_GROUP_RANGE,
                        workers,
                        true,
                    ));
                }
            }
        }
    }

    if overflow_count > 0 {
        stages.push(StageSlot::serial(StageKind::StoreOverflow, false));
    }
    if wide_count > 0 {
        stages.push(StageSlot::parallel(
            StageKind::StoreWide,
            wide_count,
            MIN_WIDE_GROUP_RANGE,
            workers,
            false,
        ));
    }

    // Wrap mutable shared buffers in raw-pointer handles before entering the scoped worker group.
    // Every stage's writes are strictly disjoint across blocks and separated by Acquire/Release
    // stage barriers; overflow stages have `block_count == 1` so only one worker runs them.
    let states_sync = SyncSlice::from_slice(states);
    let wide_sync = SyncSlice::from_slice(wide_constraints);

    // Prepare overflow slice capacity up front so overflow stages only touch the backing slice.
    // We initialize the overflow constraints lazily in `PrepareOverflow` using an `UnsafeCell`
    // guarded by `block_count == 1`.
    struct SyncOverflow<'a>(core::cell::UnsafeCell<&'a mut Vec<ContactConstraint>>);
    // SAFETY: only accessed by the single worker that claims block 0 of serial overflow stages,
    // strictly separated by stage barriers.
    unsafe impl Sync for SyncOverflow<'_> {}
    impl SyncOverflow<'_> {
        #[inline(always)]
        // SAFETY: overflow stages set `block_count` to 1, so one worker holds this cell until the stage barrier.
        unsafe fn as_ref(&self) -> &Vec<ContactConstraint> {
            // SAFETY: caller ensures exclusive access via `block_count == 1`.
            unsafe { *self.0.get() }
        }
        #[inline(always)]
        #[allow(clippy::mut_from_ref)]
        // SAFETY: overflow stages set `block_count` to 1, so one worker holds this cell until the stage barrier.
        unsafe fn as_mut(&self) -> &mut Vec<ContactConstraint> {
            // SAFETY: caller ensures exclusive access via `block_count == 1`.
            unsafe { *self.0.get() }
        }
    }
    let overflow_cell = SyncOverflow(core::cell::UnsafeCell::new(overflow_constraints));

    // Every read of `contacts` (prepare) finishes across an Acquire/Release barrier before any
    // write to `contacts` (store).
    let contacts_sync = SyncSlice::from_slice(contacts);

    let any_restitution = CachePadded(AtomicBool::new(false));
    let active_stage = CachePadded(AtomicUsize::new(0));

    let run_stage = |slot: &StageSlot| loop {
        let block = slot.next_block.0.fetch_add(1, Ordering::Relaxed);
        if block >= slot.block_count {
            break;
        }
        let start = block * slot.block_size;
        let end = (start + slot.block_size).min(slot.item_count);
        match slot.kind {
            StageKind::InitBodyStates => {
                // SAFETY: `start..end` is disjoint across blocks of `InitBodyStates`.
                let slice = unsafe { states_sync.subslice_mut(start..end) };
                init_body_states_range(bodies, awake_bodies, slice, start);
            }
            StageKind::PrepareOverflow => {
                // SAFETY: `block_count == 1`; `states` is read-only during prepare.
                let states_ro =
                    unsafe { core::slice::from_raw_parts(states_sync.as_ptr(), states_sync.len()) };
                // SAFETY: `contacts` is read-only during prepare, before any store stage runs.
                let contacts_ro =
                    unsafe { core::slice::from_raw_parts(contacts_sync.as_ptr(), contacts_sync.len()) };
                // SAFETY: exclusive access guaranteed by `block_count == 1`.
                let ov = unsafe { overflow_cell.as_mut() };
                for &id in overflow_ids {
                    let c = contact::prepare_from(bodies, contacts_ro, states_ro, id, 0, ctx);
                    if c.restitution > 0.0 {
                        any_restitution.0.store(true, Ordering::Relaxed);
                    }
                    ov.push(c);
                }
            }
            StageKind::PrepareWide => {
                // SAFETY: `start..end` is disjoint across blocks of `PrepareWide`.
                let slice = unsafe { wide_sync.subslice_mut(start..end) };
                // SAFETY: `contacts` is read-only during prepare, before any store stage runs.
                let contacts_ro =
                    unsafe { core::slice::from_raw_parts(contacts_sync.as_ptr(), contacts_sync.len()) };
                if W::prepare_range(
                    slice,
                    &sources[start..end],
                    graph_colors,
                    bodies,
                    contacts_ro,
                    states_sync,
                    ctx,
                ) {
                    any_restitution.0.store(true, Ordering::Relaxed);
                }
            }
            StageKind::IntegrateVelocities => {
                // SAFETY: `start..end` is disjoint across blocks of `IntegrateVelocities`.
                let slice = unsafe { states_sync.subslice_mut(start..end) };
                integrate_velocities_range(bodies, awake_bodies, slice, start, ctx);
            }
            StageKind::WarmStartOverflow => {
                // SAFETY: `block_count == 1`, separated by stage barriers.
                let ov = unsafe { overflow_cell.as_ref() };
                // SAFETY: `block_count == 1`, exclusive access to `states` during serial stage.
                let states_mut = unsafe { states_sync.subslice_mut(0..states_sync.len()) };
                for c in ov.iter() {
                    contact::warm_start(c, states_mut);
                }
            }
            StageKind::WarmStartColor(color) => {
                let base = layout.color_ranges[color].start;
                // SAFETY: disjoint subslice of `wide_constraints`; disjoint dynamic bodies in color.
                let slice =
                    unsafe { core::slice::from_raw_parts(wide_sync.as_ptr().add(base + start), end - start) };
                W::warm_start_range(slice, states_sync);
            }
            StageKind::PushOverflow => {
                // SAFETY: `block_count == 1`, separated by stage barriers.
                let ov = unsafe { overflow_cell.as_mut() };
                // SAFETY: `block_count == 1`, exclusive access to `states` during serial stage.
                let states_mut = unsafe { states_sync.subslice_mut(0..states_sync.len()) };
                for c in ov.iter_mut() {
                    contact::push(c, states_mut, ctx);
                }
            }
            StageKind::PushColor(color) => {
                let base = layout.color_ranges[color].start;
                // SAFETY: disjoint subslice of `wide_constraints`; disjoint dynamic bodies in color.
                let slice = unsafe { wide_sync.subslice_mut((base + start)..(base + end)) };
                W::push_range(slice, states_sync, ctx);
            }
            StageKind::IntegratePositions => {
                // SAFETY: `start..end` is disjoint across blocks of `IntegratePositions`.
                let slice = unsafe { states_sync.subslice_mut(start..end) };
                integrate_positions_range(bodies, awake_bodies, slice, start, ctx);
            }
            StageKind::RelaxOverflow => {
                // SAFETY: `block_count == 1`, separated by stage barriers.
                let ov = unsafe { overflow_cell.as_mut() };
                // SAFETY: `block_count == 1`, exclusive access to `states` during serial stage.
                let states_mut = unsafe { states_sync.subslice_mut(0..states_sync.len()) };
                for c in ov.iter_mut() {
                    contact::relax(c, states_mut, ctx);
                }
            }
            StageKind::RelaxColor(color) => {
                let base = layout.color_ranges[color].start;
                // SAFETY: disjoint subslice of `wide_constraints`; disjoint dynamic bodies in color.
                let slice = unsafe { wide_sync.subslice_mut((base + start)..(base + end)) };
                W::relax_range(slice, states_sync, ctx);
            }
            StageKind::RestitutionOverflow => {
                // SAFETY: `block_count == 1`, separated by stage barriers.
                let ov = unsafe { overflow_cell.as_mut() };
                // SAFETY: `block_count == 1`, exclusive access to `states` during serial stage.
                let states_mut = unsafe { states_sync.subslice_mut(0..states_sync.len()) };
                for c in ov.iter_mut() {
                    contact::restitution(c, states_mut, ctx);
                }
            }
            StageKind::RestitutionColor(color) => {
                let base = layout.color_ranges[color].start;
                // SAFETY: disjoint subslice of `wide_constraints`; disjoint dynamic bodies in color.
                let slice = unsafe { wide_sync.subslice_mut((base + start)..(base + end)) };
                W::restitution_range(slice, states_sync, ctx);
            }
            StageKind::StoreOverflow => {
                // SAFETY: `block_count == 1`, separated by stage barriers.
                let ov = unsafe { overflow_cell.as_ref() };
                for c in ov.iter() {
                    let mut ni = [0.0f32; crate::constants::MAX_MANIFOLD_POINTS];
                    let mut tni = [0.0f32; crate::constants::MAX_MANIFOLD_POINTS];
                    for (j, cp) in c.points.iter().take(c.point_count).enumerate() {
                        ni[j] = cp.normal_impulse;
                        tni[j] = cp.total_normal_impulse;
                    }
                    let friction =
                        Vec3::blend2(c.friction_impulse.x, c.tangent1, c.friction_impulse.y, c.tangent2);
                    contacts_sync.store_manifold_impulses(
                        c.contact_id,
                        friction,
                        c.twist_impulse,
                        c.rolling_impulse,
                        &ni,
                        &tni,
                    );
                }
            }
            StageKind::StoreWide => {
                // SAFETY: `start..end` is disjoint across blocks; every contact id is unique.
                let slice =
                    unsafe { core::slice::from_raw_parts(wide_sync.as_ptr().add(start), end - start) };
                W::store_range(slice, contacts_sync);
            }
        }
        slot.done_blocks.0.fetch_add(1, Ordering::Release);
    };

    executor.run_workers(workers, &|worker_idx| {
        if worker_idx == 0 {
            for (stage_idx, slot) in stages.iter().enumerate() {
                if slot.needs_restitution && !any_restitution.0.load(Ordering::Relaxed) {
                    continue;
                }
                if stage_idx > 0 {
                    active_stage.0.store(stage_idx, Ordering::Release);
                }
                run_stage(slot);
                let mut backoff = StageBackoff::new();
                while slot.done_blocks.0.load(Ordering::Acquire) < slot.block_count {
                    backoff.snooze();
                }
            }
            active_stage.0.store(STAGE_DONE, Ordering::Release);
        } else {
            let mut cursor = 0usize;
            let mut backoff = StageBackoff::new();
            loop {
                let stage_idx = active_stage.0.load(Ordering::Acquire);
                if stage_idx == STAGE_DONE {
                    break;
                }
                if stage_idx < cursor {
                    backoff.snooze();
                    continue;
                }
                backoff.reset();
                run_stage(&stages[stage_idx]);
                cursor = stage_idx + 1;
            }
        }
    });

    let stats = SolveStats {
        constraints: overflow_count + layout.total_colored_contacts,
        overflow_constraints: overflow_count,
        awake_bodies: awake_count,
    };
    debug_assert!(overflow_constraints.iter().all(|c| c.dynamic_a || c.dynamic_b));
    stats
}
