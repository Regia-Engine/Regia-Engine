// SPDX-License-Identifier: MPL-2.0
//! CPU memory accounting by engine subsystem (`docs/specs/10-core.md` § 3.3, ADR-539).
//!
//! - [`TaggingAllocator`] is an opt-in global allocator. A host installs it in dev builds,
//!   tests and soaks (`#[global_allocator] static A: TaggingAllocator = TaggingAllocator::system();`);
//!   every heap allocation is then counted against the [`Subsystem`] the allocating thread was
//!   working for, and freed against the same one, wherever the free happens.
//! - [`enter`] marks the running thread as working for a subsystem until the returned
//!   [`MemoryScope`] drops. Scopes nest: the innermost wins. Work outside every scope counts as
//!   [`Subsystem::Unscoped`]. Engine entry points (level spawn and unload, asset loads, the
//!   physics step, the audio drain, the frame render) open their own scope.
//! - [`snapshot`] reads the ledger; [`MemorySnapshot::growth_since`] compares two snapshots and
//!   [`LeakCheck`] judges a series of samples taken over repeated load/unload cycles.
//!
//! - [`set_alloc_failure_hook`] sets a function run when an allocation fails, before Rust's
//!   `handle_alloc_error` aborts (ADR-11031). [`TaggingAllocator`] and the header-free
//!   [`ReportingAllocator`] (for shipped games) both honour it; [`alloc_failures`] counts the
//!   failures and [`fallible`] marks the attempts whose failure the caller handles.
//!
//! Without the allocator installed nothing is counted: [`tracking_installed`] is `false` and every
//! total is 0, and [`enter`] costs one thread-local store. With it, each allocation costs a
//! 16-byte (or alignment-sized) header and a handful of relaxed loads and stores to the running
//! thread's own block of the ledger.
//!
//! The ledger is kept per thread (ADR-16269): each thread counts into a block no other thread
//! writes, and [`snapshot`] sums the blocks, so live bytes and allocation counts are exact. Peaks
//! are approximate: a block adds its bytes to the shared high-water mark only once it holds
//! [`PEAK_PUBLISH_THRESHOLD`] unpublished bytes, so a reported peak may be up to
//! [`peak_slack_bytes`] below the true one. [`exact_peaks`] makes them exact while its guard
//! lives.
//!
//! Counting has a switch (ADR-14509): [`TaggingAllocator::counting_off`] installs the allocator
//! with counting off, [`enable_counting`] and [`disable_counting`] turn it on and off at run time,
//! and [`counting_enabled`] reads it. While it is off, an allocation does no atomic
//! read-modify-write at all, so threads allocating in parallel do not contend on the ledger's
//! cache lines, and [`snapshot`] reports `tracking: false`.
//!
//! [`release_free_memory`] asks the C allocator to hand freed pages back to the system.

use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

mod alloc_failure;
mod owners;
mod release;
mod reporting;
mod tagging;
mod trace;

pub use alloc_failure::{
    AllocFailureHook, AllocFailureStats, alloc_failure_hook_set, alloc_failures, capturing_backtrace,
    capturing_backtrace_now, fallible, set_alloc_failure_hook, set_alloc_failure_hook_if_unset,
    take_alloc_failure_hook,
};
pub use owners::{
    MAX_OWNERS, MemoryOwner, OwnerMemory, OwnerSnapshot, current_owner, enter_owner, owner_snapshot,
    scoped_owner,
};
pub use release::release_free_memory;
pub use reporting::ReportingAllocator;
pub use tagging::TaggingAllocator;
pub use trace::{
    AllocationTrace, CallFrame, CallPath, FrameScope, MAX_FRAMES, MAX_PATH_DEPTH, MAX_TRACE_CAPACITY,
    TraceConfig, TraceStatus, TracedAllocation, arm_trace, disarm_trace, frame, scoped_frame, trace_mark,
    trace_snapshot, trace_status, untraced,
};

/// What part of the engine a heap allocation was made for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Subsystem {
    /// Outside every scope: host code, start-up, the standard library, worker pools.
    #[default]
    Unscoped = 0,
    /// Scene and level spawning, unloading and snapshots (`regia_scene`).
    Scene,
    /// Asset loads and decoding (`regia_asset`).
    Assets,
    /// The renderer's CPU side: frame building, uploads, caches (`regia_render`).
    Render,
    /// Terrain streaming, scatter and simulation (`regia_terrain`).
    Terrain,
    /// The physics step (`regia_physics`).
    Physics,
    /// Audio voices and mixing requests (`regia_audio`).
    Audio,
    /// Animation evaluation (`regia_animation`).
    Animation,
    /// Navigation meshes and queries (`regia_nav`).
    Navigation,
    /// Runtime UI (`regia_ui`).
    Ui,
    /// Particles and decals (`regia_vfx`).
    Vfx,
    /// Telemetry records and sinks (`regia_telemetry`).
    Telemetry,
    /// The agent protocol server (`regia_agent`).
    Agent,
    /// Game code that opens its own scope.
    Gameplay,
}

impl Subsystem {
    /// Number of subsystems.
    pub const COUNT: usize = 14;

    /// Every subsystem, in report order (the discriminant order).
    pub const ALL: [Self; Self::COUNT] = [
        Self::Unscoped,
        Self::Scene,
        Self::Assets,
        Self::Render,
        Self::Terrain,
        Self::Physics,
        Self::Audio,
        Self::Animation,
        Self::Navigation,
        Self::Ui,
        Self::Vfx,
        Self::Telemetry,
        Self::Agent,
        Self::Gameplay,
    ];

    /// Stable snake-case name (agent protocol, telemetry).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Unscoped => "unscoped",
            Self::Scene => "scene",
            Self::Assets => "assets",
            Self::Render => "render",
            Self::Terrain => "terrain",
            Self::Physics => "physics",
            Self::Audio => "audio",
            Self::Animation => "animation",
            Self::Navigation => "navigation",
            Self::Ui => "ui",
            Self::Vfx => "vfx",
            Self::Telemetry => "telemetry",
            Self::Agent => "agent",
            Self::Gameplay => "gameplay",
        }
    }

    /// The subsystem named `name` ([`Subsystem::name`]).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    /// The subsystem stored in an allocation header; an unknown tag is [`Subsystem::Unscoped`].
    fn from_tag(tag: u8) -> Self {
        Self::ALL.get(usize::from(tag)).copied().unwrap_or(Self::Unscoped)
    }
}

impl std::fmt::Display for Subsystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Unpublished bytes a ledger row of one thread block may hold before it adds them to the row's
/// published live bytes and raises the published peak (ADR-16269).
///
/// Allocations and frees count into the running thread's own block; only a change that takes the
/// block's unpublished bytes to this amount or more writes a cache line other threads write. Small
/// blocks allocated and freed in turn (a frame's scratch vectors, strings, boxed messages) stay
/// under it and never touch a shared line; a single block of this size or larger publishes at once,
/// so the large buffers that make up most peaks are in the published peak the moment they exist.
/// The cost is the peak's slack: see [`peak_slack_bytes`].
pub const PEAK_PUBLISH_THRESHOLD: u64 = 64 * 1024;

/// Thread blocks one thread each owns (written with plain loads and stores, no read-modify-write).
const OWNED_BLOCKS: usize = 128;
/// Blocks shared by the threads past [`OWNED_BLOCKS`] and by a thread whose thread-locals are gone
/// (written with atomic read-modify-writes).
const SHARED_BLOCKS: usize = 8;
const BLOCKS: usize = OWNED_BLOCKS + SHARED_BLOCKS;
const _: () = assert!(BLOCKS < UNCLAIMED as usize && SHARED_BLOCKS <= 8);

/// Ledger rows: one per subsystem, then one per owner id ([`owners::owner_row`]).
const ROWS: usize = Subsystem::COUNT + MAX_OWNERS;

/// One ledger row's counters in one thread block. Bytes and counts are wrapping signed deltas: a
/// block freed on another thread than the one that made it subtracts from the freeing thread's
/// block, so one block's counter may wrap below zero; the sum over all blocks does not.
struct Row {
    live_bytes: AtomicU64,
    live_allocations: AtomicU64,
    total_allocations: AtomicU64,
    total_bytes: AtomicU64,
    /// Bytes counted into `live_bytes` here and not yet added to the row's [`Published`] live
    /// bytes. Never below zero: a loss larger than it is published at once.
    pending: AtomicU64,
}

impl Row {
    const fn new() -> Self {
        Self {
            live_bytes: AtomicU64::new(0),
            live_allocations: AtomicU64::new(0),
            total_allocations: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            pending: AtomicU64::new(0),
        }
    }
}

/// One thread's share of the ledger: every row, and the process total's unpublished bytes. 128-byte
/// aligned so two threads' blocks never share a cache line (adjacent-line prefetch pulls lines in
/// pairs on x86_64).
#[repr(align(128))]
struct Block {
    rows: [Row; ROWS],
    total_pending: AtomicU64,
}

impl Block {
    const fn new() -> Self {
        Self {
            rows: [const { Row::new() }; ROWS],
            total_pending: AtomicU64::new(0),
        }
    }
}

/// A row's (or the process total's) published live bytes and peak, on cache lines of their own.
/// `live` is the true live bytes less every block's unpublished bytes, so it never exceeds the true
/// value; `peak` is the highest `live` reached.
#[repr(align(128))]
struct Published {
    live: AtomicU64,
    peak: AtomicU64,
}

impl Published {
    const fn new() -> Self {
        Self {
            live: AtomicU64::new(0),
            peak: AtomicU64::new(0),
        }
    }

    /// Adds `bytes` to the published live bytes and raises the peak to the result.
    fn publish(&self, bytes: u64) {
        let live = self.live.fetch_add(bytes, Ordering::Relaxed).wrapping_add(bytes);
        // Other blocks' unpublished bytes can hold the published value below zero for a while.
        if (live as i64) > 0 {
            raise_peak(&self.peak, live);
        }
    }

    /// Takes `bytes` off the published live bytes.
    fn unpublish(&self, bytes: u64) {
        self.live.fetch_sub(bytes, Ordering::Relaxed);
    }
}

/// Raises `peak` to `live` when `live` is higher. A plain load first: once the peak is set, most
/// publishes only read its cache line instead of writing it.
fn raise_peak(peak: &AtomicU64, live: u64) {
    if live > peak.load(Ordering::Relaxed) {
        peak.fetch_max(live, Ordering::Relaxed);
    }
}

/// How one ledger update writes the running thread's block.
#[derive(Clone, Copy)]
struct Writer {
    /// The block is the running thread's own: plain loads and stores, since no other thread writes
    /// it (readers only load). Otherwise it is a shared block and every write is a read-modify-write.
    owned: bool,
    /// Publish every change at once ([`exact_peaks`]).
    exact: bool,
}

impl Writer {
    fn add(self, counter: &AtomicU64, amount: u64) {
        if self.owned {
            counter.store(
                counter.load(Ordering::Relaxed).wrapping_add(amount),
                Ordering::Relaxed,
            );
        } else {
            counter.fetch_add(amount, Ordering::Relaxed);
        }
    }

    fn sub(self, counter: &AtomicU64, amount: u64) {
        if self.owned {
            counter.store(
                counter.load(Ordering::Relaxed).wrapping_sub(amount),
                Ordering::Relaxed,
            );
        } else {
            counter.fetch_sub(amount, Ordering::Relaxed);
        }
    }

    /// Empties `pending`, returning what it held.
    fn take(self, pending: &AtomicU64) -> u64 {
        if self.owned {
            let held = pending.load(Ordering::Relaxed);
            pending.store(0, Ordering::Relaxed);
            held
        } else {
            pending.swap(0, Ordering::Relaxed)
        }
    }

    /// Counts `bytes` gained: they wait in `pending` until it reaches [`PEAK_PUBLISH_THRESHOLD`].
    fn gain(self, pending: &AtomicU64, published: &Published, bytes: u64) {
        let held = if self.owned {
            let held = pending.load(Ordering::Relaxed).wrapping_add(bytes);
            pending.store(held, Ordering::Relaxed);
            held
        } else {
            pending.fetch_add(bytes, Ordering::Relaxed).wrapping_add(bytes)
        };
        if self.exact || held >= PEAK_PUBLISH_THRESHOLD {
            let held = self.take(pending);
            if held != 0 {
                published.publish(held);
            }
        }
    }

    /// Counts `bytes` lost: from `pending` while it holds them, the rest straight off the
    /// published bytes, so the published value never exceeds the true one.
    fn lose(self, pending: &AtomicU64, published: &Published, bytes: u64) {
        let held = if self.exact {
            self.take(pending)
        } else if self.owned {
            let held = pending.load(Ordering::Relaxed);
            pending.store(held.saturating_sub(bytes), Ordering::Relaxed);
            held
        } else {
            pending
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                    Some(held.saturating_sub(bytes))
                })
                .unwrap_or_else(|held| held)
        };
        if self.exact && held > bytes {
            published.publish(held - bytes);
        } else if held < bytes {
            published.unpublish(bytes - held);
        }
    }

    /// Counts a new block of `bytes` in `row`.
    fn add_block(self, row: &Row, published: &Published, bytes: u64) {
        self.add(&row.live_bytes, bytes);
        self.add(&row.live_allocations, 1);
        self.add(&row.total_allocations, 1);
        self.add(&row.total_bytes, bytes);
        self.gain(&row.pending, published, bytes);
    }

    /// Counts the free of a block of `bytes` in `row`.
    fn remove_block(self, row: &Row, published: &Published, bytes: u64) {
        self.sub(&row.live_bytes, bytes);
        self.sub(&row.live_allocations, 1);
        self.lose(&row.pending, published, bytes);
    }

    /// Counts a live block of `row` grown by `grown` bytes.
    fn grow(self, row: &Row, published: &Published, grown: u64) {
        self.add(&row.live_bytes, grown);
        self.add(&row.total_bytes, grown);
        self.gain(&row.pending, published, grown);
    }

    /// Counts a live block of `row` shrunk by `shrunk` bytes.
    fn shrink(self, row: &Row, published: &Published, shrunk: u64) {
        self.sub(&row.live_bytes, shrunk);
        self.lose(&row.pending, published, shrunk);
    }
}

/// A wrapping signed sum read as a count: below zero (a block freed on one thread and not yet made
/// on another, as seen by a reader between two loads) reads as zero, in the spirit of the
/// snapshot's self-consistency rules (ADR-2396).
fn non_negative(sum: u64) -> u64 {
    if sum > i64::MAX as u64 { 0 } else { sum }
}

/// Row `row`'s counters, summed over every block in use, with its peak.
fn read_row(row: usize) -> SubsystemMemory {
    let (mut live_bytes, mut live_allocations, mut total_allocations, mut total_bytes) =
        (0u64, 0u64, 0u64, 0u64);
    for_each_block(|block| {
        let r = &block.rows[row];
        live_bytes = live_bytes.wrapping_add(r.live_bytes.load(Ordering::Relaxed));
        live_allocations = live_allocations.wrapping_add(r.live_allocations.load(Ordering::Relaxed));
        total_allocations = total_allocations.wrapping_add(r.total_allocations.load(Ordering::Relaxed));
        total_bytes = total_bytes.wrapping_add(r.total_bytes.load(Ordering::Relaxed));
    });
    let live_bytes = non_negative(live_bytes);
    SubsystemMemory {
        live_bytes,
        peak_bytes: PUBLISHED[row].peak.load(Ordering::Relaxed).max(live_bytes),
        live_allocations: non_negative(live_allocations),
        total_allocations,
        total_bytes,
    }
}

/// Row `row`'s live bytes, summed over every block in use.
fn row_live_bytes(row: usize) -> u64 {
    let mut live = 0u64;
    for_each_block(|block| live = live.wrapping_add(block.rows[row].live_bytes.load(Ordering::Relaxed)));
    non_negative(live)
}

/// Runs `f` on every block a thread has written: the owned blocks handed out so far and the
/// shared blocks marked in use.
fn for_each_block(mut f: impl FnMut(&Block)) {
    let owned = NEXT_BLOCK.load(Ordering::Relaxed).min(OWNED_BLOCKS);
    THREAD_BLOCKS[..owned].iter().for_each(&mut f);
    let shared = SHARED_IN_USE.load(Ordering::Relaxed);
    for (i, block) in THREAD_BLOCKS[OWNED_BLOCKS..].iter().enumerate() {
        if shared & (1 << i) != 0 {
            f(block);
        }
    }
}

/// Thread blocks in use: the owned blocks handed out and the shared blocks written.
fn blocks_in_use() -> u64 {
    let owned = NEXT_BLOCK.load(Ordering::Relaxed).min(OWNED_BLOCKS) as u64;
    owned + u64::from(SHARED_IN_USE.load(Ordering::Relaxed).count_ones())
}

/// How far below the true peak a reported peak can be, now: [`PEAK_PUBLISH_THRESHOLD`] times the
/// thread blocks in use (ADR-16269).
///
/// Every [`SubsystemMemory::peak_bytes`], [`MemorySnapshot::peak_bytes`] and owner peak
/// ([`owner_snapshot`]) is the published high-water mark or the live bytes at the read, whichever
/// is higher. The published value leaves out the bytes each thread block holds unpublished, less
/// than [`PEAK_PUBLISH_THRESHOLD`] per block, so a reported peak `p` of a true peak `t` satisfies
/// `p >= t - peak_slack_bytes()`; with no allocation in flight on another thread during the read,
/// also `p <= t`. A block is a thread's own from its first counted allocation
/// (up to 128 threads; later threads share 8 blocks) and stays in use after the thread ends, since
/// its blocks may still be live. Live bytes and allocation counts are exact.
///
/// Inside [`exact_peaks`] every change publishes at once and the slack is the bytes that were
/// unpublished when it began, none in a row no thread had touched.
#[must_use]
pub fn peak_slack_bytes() -> u64 {
    PEAK_PUBLISH_THRESHOLD.saturating_mul(blocks_in_use())
}

/// The next owned block a new thread takes; past [`OWNED_BLOCKS`] threads share.
static NEXT_BLOCK: AtomicUsize = AtomicUsize::new(0);
/// Bit `i`: shared block `i` has been written.
static SHARED_IN_USE: AtomicU8 = AtomicU8::new(0);

/// Block `shard` (a [`ThreadState::shard`]) and whether its thread owns it; an unclaimed shard
/// claims the running thread's block first.
#[inline]
fn block_at(shard: u8) -> (&'static Block, bool) {
    let index = if shard == UNCLAIMED {
        claim_thread_block()
    } else {
        shard
    };
    let index = usize::from(index).min(BLOCKS - 1);
    (&THREAD_BLOCKS[index], index < OWNED_BLOCKS)
}

/// The running thread's first counted change: marks the ledger installed and claims the thread's
/// block. Out of line, so the per-allocation path only compares the shard it already read.
#[cold]
#[inline(never)]
fn claim_thread_block() -> u8 {
    if !INSTALLED.load(Ordering::Relaxed) {
        INSTALLED.store(true, Ordering::Relaxed);
    }
    STATE
        .try_with(|state| {
            let mut st = state.get();
            if st.shard == UNCLAIMED {
                st.shard = claim_block();
                state.set(st);
            }
            st.shard
        })
        .unwrap_or_else(|_| {
            // A thread whose thread-locals are already gone writes the first shared block.
            mark_shared(0);
            OWNED_BLOCKS as u8
        })
}

/// Hands the running thread an owned block, or a shared one once every owned block is taken.
fn claim_block() -> u8 {
    let n = NEXT_BLOCK.fetch_add(1, Ordering::Relaxed);
    if n < OWNED_BLOCKS {
        return n as u8;
    }
    let shared = (n - OWNED_BLOCKS) % SHARED_BLOCKS;
    mark_shared(shared);
    (OWNED_BLOCKS + shared) as u8
}

fn mark_shared(shared: usize) {
    let bit = 1u8 << shared;
    if SHARED_IN_USE.load(Ordering::Relaxed) & bit == 0 {
        SHARED_IN_USE.fetch_or(bit, Ordering::Relaxed);
    }
}

/// `ThreadState::shard` before the thread's first counted allocation.
const UNCLAIMED: u8 = u8::MAX;

static THREAD_BLOCKS: [Block; BLOCKS] = [const { Block::new() }; BLOCKS];
/// Every row's published live bytes and peak.
static PUBLISHED: [Published; ROWS] = [const { Published::new() }; ROWS];
/// The process total's published live bytes and peak.
static TOTALS: Published = Published::new();
/// Open [`exact_peaks`] guards.
static EXACT_PEAKS: AtomicU32 = AtomicU32::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);
/// Whether any [`TaggingAllocator`] has made an allocation, counted or not.
static PRESENT: AtomicBool = AtomicBool::new(false);
/// The counting switch: [`COUNT_DEFAULT`], [`COUNT_ON`] or [`COUNT_OFF`]. Written only by
/// [`enable_counting`] and [`disable_counting`], so the allocator's per-allocation load of it hits
/// a cache line that stays shared.
static COUNTING: AtomicU8 = AtomicU8::new(COUNT_DEFAULT);
/// Each allocator follows its own default ([`TaggingAllocator::counting_off`]).
const COUNT_DEFAULT: u8 = 0;
/// Every allocator counts ([`enable_counting`]).
const COUNT_ON: u8 = 1;
/// No allocator counts ([`disable_counting`]).
const COUNT_OFF: u8 = 2;

/// The running thread's allocator state in one thread-local (ADR-16309): the subsystem tag and
/// owner row the allocator writes into each header, and the ledger-block index it counts into.
/// Packed into a single cell so the allocator reads all three with one thread-local access where
/// the header path needs them together, instead of three separate accesses.
#[derive(Clone, Copy)]
struct ThreadState {
    tag: u8,
    owner: u8,
    shard: u8,
}

thread_local! {
    /// The running thread's [`ThreadState`]. Const-initialized with no destructor, so the
    /// allocator may read it at any time (including during thread teardown).
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static STATE: Cell<ThreadState> = const {
        Cell::new(ThreadState {
            tag: 0,
            owner: 0,
            shard: UNCLAIMED,
        })
    };
}

#[cfg(test)]
thread_local! {
    /// Ledger updates (`record_alloc`, `record_free`, `record_resize`) made on this thread: the
    /// unit tests' witness that an uncounted allocation touches no shared counter.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static LEDGER_UPDATES: Cell<u64> = const { Cell::new(0) };
}

/// Counts one ledger update on this thread (test builds only).
#[cfg(test)]
fn note_ledger_update() {
    let _ = LEDGER_UPDATES.try_with(|n| n.set(n.get() + 1));
}

#[cfg(not(test))]
#[inline(always)]
fn note_ledger_update() {}

/// Ledger updates made on this thread so far (test builds only).
#[cfg(test)]
fn ledger_updates() -> u64 {
    LEDGER_UPDATES.try_with(Cell::get).unwrap_or(0)
}

/// Whether a new allocation of an allocator whose own default is `count_by_default` is counted.
/// Relaxed loads only: the flags are read-mostly, so this adds no cross-thread traffic.
fn counting_now(count_by_default: bool) -> bool {
    if !PRESENT.load(Ordering::Relaxed) {
        PRESENT.store(true, Ordering::Relaxed);
    }
    match COUNTING.load(Ordering::Relaxed) {
        COUNT_ON => true,
        COUNT_OFF => false,
        _ => count_by_default,
    }
}

/// The ledger row of subsystem tag `tag`; an unknown tag is [`Subsystem::Unscoped`]'s.
fn subsystem_row(tag: u8) -> usize {
    let row = usize::from(tag);
    if row < Subsystem::COUNT { row } else { 0 }
}

/// Block `shard`'s block and how it is written now.
#[inline]
fn writer_at(shard: u8) -> (&'static Block, Writer) {
    let (block, owned) = block_at(shard);
    let exact = EXACT_PEAKS.load(Ordering::Relaxed) != 0;
    (block, Writer { owned, exact })
}

/// The running thread's [`ThreadState`] in one thread-local read; once its thread-locals are gone,
/// no tags and an unclaimed block.
#[inline]
fn current_state() -> ThreadState {
    STATE.try_with(Cell::get).unwrap_or(ThreadState {
        tag: 0,
        owner: 0,
        shard: UNCLAIMED,
    })
}

/// The running thread's block index ([`UNCLAIMED`] before its first counted change).
#[inline]
fn current_shard() -> u8 {
    STATE.try_with(|state| state.get().shard).unwrap_or(UNCLAIMED)
}

/// The running thread's tag (0 when its thread-local is already gone).
fn current_tag() -> u8 {
    STATE.try_with(|state| state.get().tag).unwrap_or(0)
}

/// The running thread's owner row (0 when none, or when its thread-local is already gone).
fn current_owner_tag() -> u8 {
    STATE.try_with(|state| state.get().owner).unwrap_or(0)
}

/// Counts a new allocation of `bytes` against `tag` and owner row `owner` (0: none) in the running
/// thread's block.
#[cfg(test)]
fn record_alloc(tag: u8, owner: u8, bytes: usize) {
    record_alloc_at(
        ThreadState {
            tag,
            owner,
            shard: current_shard(),
        },
        bytes,
    );
}

/// Counts a new allocation of `bytes` against `state`'s tag and owner row (0: none), in its block.
/// Writes that block only, unless the change publishes ([`PEAK_PUBLISH_THRESHOLD`]).
#[inline]
fn record_alloc_at(state: ThreadState, bytes: usize) {
    note_ledger_update();
    let (block, w) = writer_at(state.shard);
    if w.owned && !w.exact {
        // The common case, with the writer's mode known here so every counter update inlines to a
        // plain load and store.
        alloc_into(block, OWNED, state.tag, state.owner, bytes as u64);
    } else {
        alloc_into_other(block, w, state.tag, state.owner, bytes as u64);
    }
}

/// An owned block outside [`exact_peaks`].
const OWNED: Writer = Writer {
    owned: true,
    exact: false,
};

#[inline(always)]
fn alloc_into(block: &Block, w: Writer, tag: u8, owner: u8, bytes: u64) {
    let row = subsystem_row(tag);
    w.add_block(&block.rows[row], &PUBLISHED[row], bytes);
    w.gain(&block.total_pending, &TOTALS, bytes);
    if let Some(row) = owners::owner_row(owner) {
        w.add_block(&block.rows[row], &PUBLISHED[row], bytes);
    }
}

/// [`alloc_into`] for a shared block or inside [`exact_peaks`].
#[cold]
#[inline(never)]
fn alloc_into_other(block: &Block, w: Writer, tag: u8, owner: u8, bytes: u64) {
    alloc_into(block, w, tag, owner, bytes);
}

/// Counts the free of an allocation of `bytes` made against `tag` and owner row `owner`, in the
/// freeing thread's block.
#[inline]
fn record_free(tag: u8, owner: u8, bytes: usize) {
    note_ledger_update();
    let (block, w) = writer_at(current_shard());
    if w.owned && !w.exact {
        free_from(block, OWNED, tag, owner, bytes as u64);
    } else {
        free_from_other(block, w, tag, owner, bytes as u64);
    }
}

#[inline(always)]
fn free_from(block: &Block, w: Writer, tag: u8, owner: u8, bytes: u64) {
    let row = subsystem_row(tag);
    w.remove_block(&block.rows[row], &PUBLISHED[row], bytes);
    w.lose(&block.total_pending, &TOTALS, bytes);
    if let Some(row) = owners::owner_row(owner) {
        w.remove_block(&block.rows[row], &PUBLISHED[row], bytes);
    }
}

/// [`free_from`] for a shared block or inside [`exact_peaks`].
#[cold]
#[inline(never)]
fn free_from_other(block: &Block, w: Writer, tag: u8, owner: u8, bytes: u64) {
    free_from(block, w, tag, owner, bytes);
}

/// Counts an allocation of `tag` resized in place or moved from `old` to `new` bytes. It stays
/// with the subsystem that made it.
fn record_resize(tag: u8, owner: u8, old: usize, new: usize) {
    note_ledger_update();
    let (block, w) = writer_at(current_shard());
    let row = subsystem_row(tag);
    let owner_row = owners::owner_row(owner);
    if new >= old {
        let grown = (new - old) as u64;
        w.grow(&block.rows[row], &PUBLISHED[row], grown);
        w.gain(&block.total_pending, &TOTALS, grown);
        if let Some(row) = owner_row {
            w.grow(&block.rows[row], &PUBLISHED[row], grown);
        }
    } else {
        let shrunk = (old - new) as u64;
        w.shrink(&block.rows[row], &PUBLISHED[row], shrunk);
        w.lose(&block.total_pending, &TOTALS, shrunk);
        if let Some(row) = owner_row {
            w.shrink(&block.rows[row], &PUBLISHED[row], shrunk);
        }
    }
}

/// While alive, every counted change publishes at once ([`exact_peaks`]).
#[must_use = "exact peaks end when the guard drops"]
#[derive(Debug)]
pub struct ExactPeaks(());

impl Drop for ExactPeaks {
    fn drop(&mut self) {
        EXACT_PEAKS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Makes every peak exact until the guard drops (ADR-16269), for tests and checks that assert on a
/// peak to the byte. Guards nest and are process-wide.
///
/// While one is open, each counted allocation, resize and free adds its bytes to the published
/// counters at once (as the ledger did before thread blocks), so the shared cache lines are written
/// on every change. A thread that held unpublished bytes when the guard opened publishes them with
/// its next change of that row; until then they are the only slack ([`peak_slack_bytes`]).
pub fn exact_peaks() -> ExactPeaks {
    EXACT_PEAKS.fetch_add(1, Ordering::Relaxed);
    ExactPeaks(())
}

/// Whether an [`exact_peaks`] guard is open.
#[must_use]
pub fn exact_peaks_on() -> bool {
    EXACT_PEAKS.load(Ordering::Relaxed) != 0
}

/// While alive, heap allocations on this thread count against one [`Subsystem`] ([`enter`]).
/// Dropping it restores the subsystem that was current before. Not `Send`: a scope belongs to
/// the thread that opened it.
#[must_use = "the scope ends when the guard drops"]
pub struct MemoryScope {
    previous: u8,
    previous_owner: u8,
    previous_depth: u8,
    _thread_bound: PhantomData<*const ()>,
}

impl Drop for MemoryScope {
    fn drop(&mut self) {
        let (previous, previous_owner) = (self.previous, self.previous_owner);
        let _ = STATE.try_with(|state| {
            let mut st = state.get();
            st.tag = previous;
            st.owner = previous_owner;
            state.set(st);
        });
        trace::pop_to(self.previous_depth);
    }
}

/// Counts this thread's heap allocations against `subsystem` until the guard drops.
///
/// `let _mem = regia_core::memory::enter(Subsystem::Assets);`
///
/// Inside an owner scope ([`enter_owner`]) of another subsystem this clears the owner until the
/// guard drops; inside one of the same subsystem the owner stays (a renderer function that opens
/// its own `Render` scope is still the enclosing render owner's).
pub fn enter(subsystem: Subsystem) -> MemoryScope {
    let owner = current_owner_tag();
    let keep = owner != 0 && owners::owner_subsystem(owner) == Some(subsystem);
    enter_tagged(subsystem, if keep { owner } else { 0 })
}

/// Sets the thread's subsystem and owner row and pushes the scope onto its call path (the owner
/// when there is one, else the subsystem); the guard restores all three.
fn enter_tagged(subsystem: Subsystem, owner: u8) -> MemoryScope {
    let (previous, previous_owner) = STATE
        .try_with(|state| {
            let mut st = state.get();
            let previous = (st.tag, st.owner);
            st.tag = subsystem as u8;
            st.owner = owner;
            state.set(st);
            previous
        })
        .unwrap_or((0, 0));
    let entry = if owner == 0 {
        trace::subsystem_entry(subsystem)
    } else {
        trace::owner_entry(owner)
    };
    MemoryScope {
        previous,
        previous_owner,
        previous_depth: trace::push(entry),
        _thread_bound: PhantomData,
    }
}

/// Runs `f` inside a [`Subsystem`] scope ([`enter`]).
pub fn scoped<R>(subsystem: Subsystem, f: impl FnOnce() -> R) -> R {
    let _scope = enter(subsystem);
    f()
}

/// The subsystem this thread is working for.
#[must_use]
pub fn current() -> Subsystem {
    Subsystem::from_tag(current_tag())
}

/// Whether a [`TaggingAllocator`] is the process's global allocator (it has counted at least
/// one allocation).
#[must_use]
pub fn tracking_installed() -> bool {
    INSTALLED.load(Ordering::Relaxed)
}

/// Live heap bytes across every subsystem, when a [`TaggingAllocator`] is installed and counting
/// ([`counting_enabled`]). Exact: the sum of every thread block's live bytes.
#[must_use]
pub fn live_heap_bytes() -> Option<u64> {
    counting_enabled()
        .then(|| (0..Subsystem::COUNT).fold(0u64, |sum, row| sum.saturating_add(row_live_bytes(row))))
}

/// Whether a [`TaggingAllocator`] is the process's global allocator, counting or not (it has
/// made at least one allocation). With counting off, [`tracking_installed`] is `false` but this
/// is `true`.
#[must_use]
pub fn tagging_allocator_present() -> bool {
    PRESENT.load(Ordering::Relaxed)
}

/// Turns counting on for every [`TaggingAllocator`], whatever its own default
/// ([`TaggingAllocator::counting_off`]). Blocks allocated while counting was off stay uncounted
/// until they are freed; the ledger shows only what was allocated after this call.
pub fn enable_counting() {
    COUNTING.store(COUNT_ON, Ordering::Relaxed);
}

/// Turns counting off for every [`TaggingAllocator`]: new allocations touch no ledger counter and
/// [`snapshot`] reports `tracking: false`. Blocks counted earlier still leave the ledger when
/// freed, so turning counting back on resumes a ledger that is not skewed by them.
pub fn disable_counting() {
    COUNTING.store(COUNT_OFF, Ordering::Relaxed);
}

/// Whether the ledger is counting: a [`TaggingAllocator`] has counted an allocation and counting
/// has not been turned off since ([`disable_counting`]). `false` when no allocator is installed
/// and when one was installed with [`TaggingAllocator::counting_off`] and never enabled.
#[must_use]
pub fn counting_enabled() -> bool {
    tracking_installed() && COUNTING.load(Ordering::Relaxed) != COUNT_OFF
}

/// One subsystem's heap use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubsystemMemory {
    /// Bytes allocated and not yet freed.
    pub live_bytes: u64,
    /// Highest `live_bytes` seen, to within [`peak_slack_bytes`] below it (ADR-16269).
    pub peak_bytes: u64,
    /// Allocations not yet freed.
    pub live_allocations: u64,
    /// Allocations made since start-up.
    pub total_allocations: u64,
    /// Bytes allocated since start-up (growth by reallocation included).
    pub total_bytes: u64,
}

/// The heap ledger at (nearly) one moment ([`snapshot`]). The default is an untracked, all-zero ledger
/// that still lists every subsystem in [`Subsystem::ALL`] order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemorySnapshot {
    /// Whether a [`TaggingAllocator`] is installed and counting ([`counting_enabled`]); `false`
    /// means every number is 0.
    pub tracking: bool,
    /// Live heap bytes, all subsystems.
    pub live_bytes: u64,
    /// Highest `live_bytes` seen, to within [`peak_slack_bytes`] below it (ADR-16269).
    pub peak_bytes: u64,
    /// Per subsystem, in [`Subsystem::ALL`] order.
    pub subsystems: [(Subsystem, SubsystemMemory); Subsystem::COUNT],
}

impl Default for MemorySnapshot {
    fn default() -> Self {
        Self {
            tracking: false,
            live_bytes: 0,
            peak_bytes: 0,
            subsystems: Subsystem::ALL.map(|subsystem| (subsystem, SubsystemMemory::default())),
        }
    }
}

/// Reads the heap ledger. Allocation-free; relaxed loads of four counters per subsystem in every
/// thread block in use (the blocks are summed).
///
/// The loads are not one atomic read: an allocation on another thread while they run can be in
/// some counters and not yet in others. The snapshot is made self-consistent instead: the total
/// live bytes are the sum of the subsystem live bytes read in the same pass, and no peak is
/// below its live value (ADR-2396).
///
/// With counting off ([`counting_enabled`] is `false`) it is the untracked, all-zero
/// [`MemorySnapshot::default`].
#[must_use]
pub fn snapshot() -> MemorySnapshot {
    if !counting_enabled() {
        return MemorySnapshot::default();
    }
    let subsystems: [(Subsystem, SubsystemMemory); Subsystem::COUNT] =
        std::array::from_fn(|i| (Subsystem::ALL[i], read_row(i)));
    let live_bytes = subsystems
        .iter()
        .fold(0u64, |sum, (_, memory)| sum.saturating_add(memory.live_bytes));
    MemorySnapshot {
        tracking: true,
        live_bytes,
        peak_bytes: TOTALS.peak.load(Ordering::Relaxed).max(live_bytes),
        subsystems,
    }
}

impl MemorySnapshot {
    /// `subsystem`'s use.
    #[must_use]
    pub fn subsystem(&self, subsystem: Subsystem) -> SubsystemMemory {
        self.subsystems[subsystem as usize].1
    }

    /// Live-byte and live-allocation change of every subsystem from `earlier` to `self`.
    #[must_use]
    pub fn growth_since(&self, earlier: &Self) -> MemoryGrowth {
        let delta = |now: u64, then: u64| now as i64 - then as i64;
        MemoryGrowth {
            live_bytes: delta(self.live_bytes, earlier.live_bytes),
            subsystems: std::array::from_fn(|i| {
                let (subsystem, now) = self.subsystems[i];
                let then = earlier.subsystems[i].1;
                (
                    subsystem,
                    delta(now.live_bytes, then.live_bytes),
                    delta(now.live_allocations, then.live_allocations),
                )
            }),
        }
    }

    /// A fixed-width table for logs: totals, then one row per subsystem that ever allocated.
    #[must_use]
    pub fn table(&self) -> String {
        use std::fmt::Write as _;
        let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
        let mut out = String::new();
        if !self.tracking {
            out.push_str("CPU heap: not tracked (no TaggingAllocator installed)\n");
            return out;
        }
        let _ = writeln!(
            out,
            "CPU heap: {:.1} MiB live, {:.1} MiB peak",
            mib(self.live_bytes),
            mib(self.peak_bytes)
        );
        for (subsystem, m) in &self.subsystems {
            if m.total_allocations > 0 {
                let _ = writeln!(
                    out,
                    "  {:<11} {:>9.2} MiB live {:>9.2} MiB peak {:>8} allocs",
                    subsystem.name(),
                    mib(m.live_bytes),
                    mib(m.peak_bytes),
                    m.live_allocations
                );
            }
        }
        out
    }
}

/// The change between two [`MemorySnapshot`]s ([`MemorySnapshot::growth_since`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryGrowth {
    /// Live heap bytes gained (negative: freed).
    pub live_bytes: i64,
    /// `(subsystem, live bytes gained, live allocations gained)` in [`Subsystem::ALL`] order.
    pub subsystems: [(Subsystem, i64, i64); Subsystem::COUNT],
}

impl MemoryGrowth {
    /// Live bytes `subsystem` gained.
    #[must_use]
    pub fn bytes(&self, subsystem: Subsystem) -> i64 {
        self.subsystems[subsystem as usize].1
    }

    /// The subsystem that gained the most live bytes, with the amount (`None` when none grew).
    #[must_use]
    pub fn largest(&self) -> Option<(Subsystem, i64)> {
        self.subsystems
            .iter()
            .filter(|(_, bytes, _)| *bytes > 0)
            .max_by_key(|(_, bytes, _)| *bytes)
            .map(|(subsystem, bytes, _)| (*subsystem, *bytes))
    }
}

/// Judges whether a value stays bounded over many repeated cycles (load a level, unload it, …).
///
/// Feed it one sample per cycle ([`LeakCheck::sample`]). The first `warmup` cycles are ignored:
/// caches, pools and container capacities settle there. The rest is split into windows of
/// `window` cycles, and the growth is the peak of the last window minus the peak of the first.
/// Peaks, not single samples, so a buffer that happens to be full at one sample and empty at
/// the next does not read as growth. A leak of `b` bytes per cycle shows up as about
/// `b × (cycles − warmup − window)` bytes of growth.
#[derive(Clone, Debug)]
pub struct LeakCheck {
    warmup: u64,
    window: u64,
    cycles: u64,
    first_peak: Option<u64>,
    first_window_end: u64,
    current_peak: u64,
    current_window_start: u64,
    last_peak: Option<u64>,
}

/// What a [`LeakCheck`] measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeakVerdict {
    /// Cycles sampled (warm-up included).
    pub cycles: u64,
    /// Peak of the first window after warm-up.
    pub first_peak: u64,
    /// Peak of the last complete window.
    pub last_peak: u64,
    /// `last_peak − first_peak` (negative: shrank).
    pub growth: i64,
    /// The bound it was judged against.
    pub bound: u64,
    /// `true` when `growth ≤ bound`.
    pub bounded: bool,
}

impl LeakCheck {
    /// A check that skips `warmup` cycles and takes peaks over windows of `window` cycles
    /// (`window` is at least 1).
    #[must_use]
    pub fn new(warmup: u64, window: u64) -> Self {
        Self {
            warmup,
            window: window.max(1),
            cycles: 0,
            first_peak: None,
            first_window_end: warmup.saturating_add(window.max(1)),
            current_peak: 0,
            current_window_start: warmup,
            last_peak: None,
        }
    }

    /// Records the value after one more cycle.
    pub fn sample(&mut self, value: u64) {
        let cycle = self.cycles;
        self.cycles += 1;
        if cycle < self.warmup {
            return;
        }
        if cycle == self.current_window_start {
            self.current_peak = value;
        } else {
            self.current_peak = self.current_peak.max(value);
        }
        if self.cycles == self.current_window_start.saturating_add(self.window) {
            if self.cycles == self.first_window_end {
                self.first_peak = Some(self.current_peak);
            }
            self.last_peak = Some(self.current_peak);
            self.current_window_start = self.cycles;
        }
    }

    /// Cycles sampled so far.
    #[must_use]
    pub fn cycles(&self) -> u64 {
        self.cycles
    }

    /// The growth so far, judged against `bound` bytes. `None` until two windows after warm-up
    /// are complete.
    #[must_use]
    pub fn verdict(&self, bound: u64) -> Option<LeakVerdict> {
        let first_peak = self.first_peak?;
        let last_peak = self.last_peak?;
        if self.cycles < self.first_window_end.saturating_add(self.window) {
            return None;
        }
        // Wide arithmetic: peaks past `i64::MAX` must not overflow, nor a bound past it wrap negative.
        let growth = (i128::from(last_peak) - i128::from(first_peak))
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        Some(LeakVerdict {
            cycles: self.cycles,
            first_peak,
            last_peak,
            growth,
            bound,
            bounded: i128::from(growth) <= i128::from(bound),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_tags_are_discriminants() {
        for (i, s) in Subsystem::ALL.into_iter().enumerate() {
            assert_eq!(s as usize, i);
            assert_eq!(Subsystem::from_name(s.name()), Some(s));
            assert_eq!(Subsystem::from_tag(i as u8), s);
            assert!(s.name().bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
        }
        assert_eq!(Subsystem::from_tag(200), Subsystem::Unscoped);
        assert_eq!(Subsystem::from_name("nope"), None);
    }

    #[test]
    fn scopes_nest_and_restore() {
        assert_eq!(current(), Subsystem::Unscoped);
        {
            let _a = enter(Subsystem::Scene);
            assert_eq!(current(), Subsystem::Scene);
            scoped(Subsystem::Assets, || assert_eq!(current(), Subsystem::Assets));
            assert_eq!(current(), Subsystem::Scene);
        }
        assert_eq!(current(), Subsystem::Unscoped);
        // Another thread starts unscoped whatever this one does.
        let _b = enter(Subsystem::Physics);
        let other = std::thread::spawn(current).join().ok();
        assert_eq!(other, Some(Subsystem::Unscoped));
    }

    #[test]
    fn ledger_counts_alloc_resize_and_free_against_the_owner() {
        // The ledger is process-wide and this test binary's other tests allocate concurrently
        // through the system allocator (not counted: no TaggingAllocator here); the Gameplay
        // slot is used by nothing else in this crate's tests.
        let tag = Subsystem::Gameplay as u8;
        let before = snapshot().subsystem(Subsystem::Gameplay);
        record_alloc(tag, 0, 100);
        record_resize(tag, 0, 100, 250);
        let mid = snapshot();
        assert!(mid.tracking);
        let g = mid.subsystem(Subsystem::Gameplay);
        assert_eq!(g.live_bytes, before.live_bytes + 250);
        assert_eq!(g.live_allocations, before.live_allocations + 1);
        assert!(g.peak_bytes >= g.live_bytes);
        record_resize(tag, 0, 250, 50);
        record_free(tag, 0, 50);
        let after = snapshot();
        assert_eq!(after.subsystem(Subsystem::Gameplay).live_bytes, before.live_bytes);
        let growth = mid.growth_since(&after);
        assert_eq!(growth.bytes(Subsystem::Gameplay), 250);
        assert!(mid.table().contains("gameplay"));
    }

    /// Held by the tests that open [`exact_peaks`] and by those that need it closed: the guard is
    /// process-wide.
    static EXACT_MODE_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn exact_mode_lock() -> std::sync::MutexGuard<'static, ()> {
        EXACT_MODE_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Runs `f` on a thread of its own, so it starts with an empty block of the ledger.
    fn on_fresh_thread<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
        match std::thread::spawn(f).join() {
            Ok(r) => r,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    #[test]
    fn small_changes_stay_in_the_thread_block_and_live_bytes_stay_exact() {
        // Physics: no other test of this crate counts against it.
        let _no_exact_peaks = exact_mode_lock();
        let row = Subsystem::Physics as usize;
        let tag = Subsystem::Physics as u8;
        let before = snapshot().subsystem(Subsystem::Physics);
        let published_before = PUBLISHED[row].live.load(Ordering::Relaxed);
        let mid = on_fresh_thread(move || {
            for _ in 0..10 {
                record_alloc(tag, 0, 1000);
            }
            record_resize(tag, 0, 1000, 3000);
            snapshot().subsystem(Subsystem::Physics)
        });
        assert_eq!(mid.live_bytes, before.live_bytes + 12_000);
        assert_eq!(mid.live_allocations, before.live_allocations + 10);
        assert_eq!(mid.total_allocations, before.total_allocations + 10);
        assert_eq!(mid.total_bytes, before.total_bytes + 12_000);
        assert!(mid.peak_bytes >= mid.live_bytes);
        assert_eq!(
            PUBLISHED[row].live.load(Ordering::Relaxed),
            published_before,
            "12 000 bytes stay under the threshold: the shared counter was not written"
        );
        // Freed on another thread than the one that made them: the sum is exact again.
        on_fresh_thread(move || {
            record_resize(tag, 0, 3000, 1000);
            for _ in 0..10 {
                record_free(tag, 0, 1000);
            }
        });
        let after = snapshot().subsystem(Subsystem::Physics);
        assert_eq!(after.live_bytes, before.live_bytes);
        assert_eq!(after.live_allocations, before.live_allocations);
        // The true peak was at least `before.live_bytes + 12_000`: the reported one is within the slack.
        assert!(
            after.peak_bytes + peak_slack_bytes() >= before.live_bytes + 12_000,
            "peak {} slack {}",
            after.peak_bytes,
            peak_slack_bytes()
        );
        assert!(
            peak_slack_bytes() >= 2 * PEAK_PUBLISH_THRESHOLD,
            "two blocks in use"
        );
    }

    #[test]
    fn a_change_of_the_threshold_publishes_and_sets_the_peak() {
        // Terrain: no other test of this crate counts against it.
        let tag = Subsystem::Terrain as u8;
        let big = PEAK_PUBLISH_THRESHOLD as usize;
        let before = snapshot().subsystem(Subsystem::Terrain);
        on_fresh_thread(move || {
            record_alloc(tag, 0, 100);
            record_alloc(tag, 0, big);
            record_free(tag, 0, big);
            record_free(tag, 0, 100);
        });
        let after = snapshot().subsystem(Subsystem::Terrain);
        assert_eq!(after.live_bytes, before.live_bytes);
        // The 64 KiB block published at once, with the 100 bytes pending before it. No other
        // thread holds Terrain bytes unpublished, so the published peak is exact.
        let published_peak = PUBLISHED[Subsystem::Terrain as usize]
            .peak
            .load(Ordering::Relaxed);
        assert!(
            published_peak >= before.live_bytes + big as u64 + 100,
            "published peak {published_peak}"
        );
        assert_eq!(after.peak_bytes, published_peak.max(after.live_bytes));
    }

    #[test]
    fn exact_peaks_publish_every_change() {
        // Animation: no other test of this crate counts against it.
        let _exact_mode = exact_mode_lock();
        let tag = Subsystem::Animation as u8;
        let row = Subsystem::Animation as usize;
        let before = snapshot().subsystem(Subsystem::Animation);
        let (peak, published_live, exact) = on_fresh_thread(move || {
            let _exact = exact_peaks();
            let exact = exact_peaks_on();
            record_alloc(tag, 0, 40);
            record_alloc(tag, 0, 60);
            let published_live = PUBLISHED[row].live.load(Ordering::Relaxed);
            record_free(tag, 0, 60);
            record_free(tag, 0, 40);
            (PUBLISHED[row].peak.load(Ordering::Relaxed), published_live, exact)
        });
        assert!(exact);
        // No other thread touches the row, so its published bytes are the true live bytes.
        assert_eq!(published_live, before.live_bytes + 100);
        assert!(peak >= before.live_bytes + 100, "peak {peak}");
        assert_eq!(
            snapshot().subsystem(Subsystem::Animation).live_bytes,
            before.live_bytes
        );
    }

    #[test]
    fn a_loss_past_the_pending_bytes_lowers_the_published_bytes() {
        // Writers driven directly on a row and published pair of their own.
        let row = Row::new();
        let published = Published::new();
        let shared = Writer {
            owned: false,
            exact: false,
        };
        shared.add_block(&row, &published, 500);
        assert_eq!(row.pending.load(Ordering::Relaxed), 500);
        assert_eq!(published.live.load(Ordering::Relaxed), 0);
        shared.remove_block(&row, &published, 800);
        assert_eq!(row.pending.load(Ordering::Relaxed), 0);
        assert_eq!(published.live.load(Ordering::Relaxed) as i64, -300);
        shared.grow(&row, &published, PEAK_PUBLISH_THRESHOLD);
        assert_eq!(
            published.live.load(Ordering::Relaxed),
            PEAK_PUBLISH_THRESHOLD - 300
        );
        assert_eq!(
            published.peak.load(Ordering::Relaxed),
            PEAK_PUBLISH_THRESHOLD - 300
        );
        assert_eq!(
            row.live_bytes.load(Ordering::Relaxed),
            PEAK_PUBLISH_THRESHOLD - 300
        );
        let owned_exact = Writer {
            owned: true,
            exact: true,
        };
        owned_exact.add_block(&row, &published, 10);
        assert_eq!(
            published.peak.load(Ordering::Relaxed),
            PEAK_PUBLISH_THRESHOLD - 290
        );
        owned_exact.shrink(&row, &published, 10);
        assert_eq!(
            published.live.load(Ordering::Relaxed),
            PEAK_PUBLISH_THRESHOLD - 300
        );
        // The 10-byte block, shrunk to nothing, is still live.
        assert_eq!(row.live_allocations.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn growth_names_the_largest_grower() {
        let mut growth = MemoryGrowth::default();
        assert_eq!(growth.largest(), None);
        growth.subsystems = std::array::from_fn(|i| (Subsystem::ALL[i], 0, 0));
        growth.subsystems[Subsystem::Scene as usize].1 = 4096;
        growth.subsystems[Subsystem::Assets as usize].1 = 64;
        growth.subsystems[Subsystem::Render as usize].1 = -8192;
        assert_eq!(growth.largest(), Some((Subsystem::Scene, 4096)));
    }

    #[test]
    fn leak_check_passes_flat_series_and_catches_a_small_steady_leak() {
        // Flat after warm-up, with a sawtooth (a buffer filling and emptying) and early growth.
        let mut flat = LeakCheck::new(100, 100);
        for cycle in 0..1000u64 {
            let warm = cycle.min(100) * 64;
            let saw = (cycle % 7) * 512;
            flat.sample(1_000_000 + warm + saw);
        }
        let v = flat.verdict(0).expect("ten windows");
        assert_eq!(v.cycles, 1000);
        assert_eq!(v.growth, 0, "{v:?}");
        assert!(v.bounded);

        // 16 bytes per cycle: one small allocation never freed.
        let mut leak = LeakCheck::new(100, 100);
        for cycle in 0..1000u64 {
            leak.sample(1_000_000 + cycle * 16);
        }
        let v = leak.verdict(8 * 1024).expect("ten windows");
        assert_eq!(v.growth, 800 * 16);
        assert!(!v.bounded, "{v:?}");
    }

    #[test]
    fn leak_check_needs_two_windows() {
        let mut check = LeakCheck::new(10, 10);
        for _ in 0..29 {
            check.sample(1);
        }
        assert!(check.verdict(0).is_none());
        check.sample(1);
        assert_eq!(check.verdict(0).map(|v| v.growth), Some(0));
    }
}
