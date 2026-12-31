// SPDX-License-Identifier: MPL-2.0
//! Hand-off between the game thread and the real-time audio callback.
//!
//! The callback never waits on a lock. A slot the game thread holds is a miss: the callback
//! counts it, writes a linear fade from the last good block down to silence, and returns.
//! A published value is swapped in under a try-read; the previous value is retired through a
//! bounded queue and dropped on the game thread, so the callback does not free it.
//!
//! The ring is a single-producer single-consumer bounded buffer: the producer stores the value,
//! releases the slot, then publishes the advanced tail. The consumer acquires the tail before it
//! takes the value. The swap keeps the callback's clone alive until the game thread reclaims it,
//! which is the quiescent-state rule for freeing shared state (the reader never frees).
//!
//! No plugin processing runs on the callback thread. Regia hosts no audio plugins; a host for them
//! runs the plugin on a thread of its own and hands finished blocks over through a [`SpscRing`],
//! with a late block handled as a miss. A plugin may lock, allocate or crash, and none of the rules
//! above can be enforced on its code (ADR-16810).

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockWriteGuard, TryLockError};

use kira::Frame;

static MISSES: AtomicU64 = AtomicU64::new(0);
static FADES: AtomicU64 = AtomicU64::new(0);
static CALLBACK_ALLOCS: AtomicU64 = AtomicU64::new(0);
static CALLBACKS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Counters for the real-time callback, read by `audio.rt_stats` and the frame profiler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RtStats {
    /// Try-locks and full hand-off queues the callback refused to wait on.
    pub misses: u64,
    /// Blocks the callback replaced with a fade to silence.
    pub fades: u64,
    /// Heap allocations observed while a callback scope was entered.
    pub callback_allocs: u64,
    /// Callback scopes entered on this process (one per entry from depth zero).
    pub callbacks: u64,
}

/// The counters since process start. They only increase.
#[must_use]
pub fn rt_stats() -> RtStats {
    RtStats {
        misses: MISSES.load(Ordering::Relaxed),
        fades: FADES.load(Ordering::Relaxed),
        callback_allocs: CALLBACK_ALLOCS.load(Ordering::Relaxed),
        callbacks: CALLBACKS.load(Ordering::Relaxed),
    }
}

/// Counts one refused wait.
pub fn note_miss() {
    MISSES.fetch_add(1, Ordering::Relaxed);
}

/// Counts one fade written in place of a block the callback could not take.
pub fn note_fade() {
    FADES.fetch_add(1, Ordering::Relaxed);
}

/// Counts one heap allocation when the calling thread is inside a callback scope.
///
/// A counting allocator calls this from `alloc`. The depth flag lives in thread-local
/// storage that is read with `try_with`, so the check does not allocate again.
pub fn note_alloc() {
    let inside = DEPTH.try_with(|depth| depth.get() > 0).unwrap_or(false);
    if inside {
        CALLBACK_ALLOCS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Enters the callback scope. The first enter on a thread counts one callback.
pub fn enter_callback() {
    DEPTH.with(|depth| {
        let next = depth.get();
        if next == 0 {
            CALLBACKS.fetch_add(1, Ordering::Relaxed);
        }
        depth.set(next.wrapping_add(1));
    });
}

/// Leaves one callback scope entered by [`enter_callback`].
pub fn leave_callback() {
    DEPTH.with(|depth| {
        depth.set(depth.get().saturating_sub(1));
    });
}

/// A callback scope. Dropping it leaves the scope, including on unwind.
#[derive(Debug)]
pub struct CallbackScope;

impl CallbackScope {
    /// Enters the scope. Nesting is allowed; only the outermost enter counts a callback.
    #[must_use]
    pub fn enter() -> Self {
        enter_callback();
        Self
    }
}

impl Drop for CallbackScope {
    fn drop(&mut self) {
        leave_callback();
    }
}

/// The last block the callback rendered, so the next miss can fade from it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LastBlock {
    /// Left sample of the last good frame.
    pub left: f32,
    /// Right sample of the last good frame.
    pub right: f32,
}

impl LastBlock {
    /// A block with these channel values.
    #[must_use]
    pub fn from_samples(left: f32, right: f32) -> Self {
        Self { left, right }
    }

    /// A block copied from one rendered frame.
    #[must_use]
    pub fn from_frame(frame: Frame) -> Self {
        Self {
            left: frame.left,
            right: frame.right,
        }
    }

    /// Writes a fade from this block into `out` and keeps the last written frame.
    ///
    /// Frame `i` of `n` is `from * (1 - (i + 1) / n)`, so the block ends at silence and each
    /// step is `from / n`. An empty `out` leaves the block unchanged.
    pub fn fade_into(&mut self, out: &mut [Frame]) {
        let end = fade_frames(
            Frame {
                left: self.left,
                right: self.right,
            },
            out,
        );
        self.left = end.left;
        self.right = end.right;
    }
}

impl Default for LastBlock {
    fn default() -> Self {
        Self {
            left: 0.0,
            right: 0.0,
        }
    }
}

/// Linear fade of `out` from `from` to silence.
///
/// Frame `i` of `n` (both channels) is `from * (1 - (i + 1) / n)`. The last frame is zero
/// when `n > 0`. Returns the last frame written, or `from` when `out` is empty.
#[must_use]
pub fn fade_frames(from: Frame, out: &mut [Frame]) -> Frame {
    let n = out.len();
    if n == 0 {
        return from;
    }
    let steps = n as f32;
    let mut last = from;
    for (i, frame) in out.iter_mut().enumerate() {
        let gain = 1.0 - (i as f32 + 1.0) / steps;
        last = Frame {
            left: from.left * gain,
            right: from.right * gain,
        };
        *frame = last;
    }
    last
}

/// Fills `buf` with `n` mono samples fading from `from` to silence, when `buf` already has room.
///
/// Returns false when `n` exceeds the buffer's capacity: the buffer is left unchanged and nothing
/// is allocated. `n == 0` clears the buffer.
pub fn paint_mono_fade(buf: &mut Vec<f32>, from: f32, n: usize) -> bool {
    if n > buf.capacity() {
        return false;
    }
    buf.clear();
    buf.resize(n, 0.0);
    if n == 0 {
        return true;
    }
    let steps = n as f32;
    for (i, sample) in buf.iter_mut().enumerate() {
        let gain = 1.0 - (i as f32 + 1.0) / steps;
        *sample = from * gain;
    }
    true
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A slot the game thread may lock and the callback only tries.
///
/// The mutex is locked once in [`TrySlot::new`], off the callback, so the first operating-system
/// lock allocation is not inside the callback.
#[derive(Debug)]
pub struct TrySlot<T> {
    inner: Mutex<T>,
}

impl<T> TrySlot<T> {
    /// A slot holding `value`. Locks the mutex once before returning.
    pub fn new(value: T) -> Self {
        let inner = Mutex::new(value);
        drop(lock_mutex(&inner));
        Self { inner }
    }

    /// Runs `body` when the slot is free. A miss counts a miss and a fade and returns `None`.
    pub fn try_with<R>(&self, body: impl FnOnce(&mut T) -> R) -> Option<R> {
        match self.inner.try_lock() {
            Ok(mut guard) => Some(body(&mut guard)),
            Err(TryLockError::Poisoned(poisoned)) => Some(body(&mut poisoned.into_inner())),
            Err(TryLockError::WouldBlock) => {
                note_miss();
                note_fade();
                None
            }
        }
    }

    /// Runs `body` on the game thread, waiting for the slot.
    pub fn with<R>(&self, body: impl FnOnce(&mut T) -> R) -> R {
        let mut guard = lock_mutex(&self.inner);
        body(&mut guard)
    }

    /// Holds the slot. The callback's [`TrySlot::try_with`] returns while this guard lives,
    /// including on the thread that holds it (`Mutex` is not reentrant).
    pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
        lock_mutex(&self.inner)
    }
}

/// Single-producer single-consumer queue of `capacity` slots.
///
/// `try_push` and `try_pop` never wait. A full queue or a busy slot returns the value or
/// `None` without counting; the caller counts the miss. Every slot mutex is locked once in
/// [`SpscRing::new`].
#[derive(Debug)]
pub struct SpscRing<T> {
    slots: Box<[Mutex<Option<T>>]>,
    head: AtomicUsize,
    tail: AtomicUsize,
}

impl<T> SpscRing<T> {
    /// A ring of at least one slot. `capacity` of zero becomes one.
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let mut slots = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            let slot = Mutex::new(None);
            drop(lock_mutex(&slot));
            slots.push(slot);
        }
        Self {
            slots: slots.into_boxed_slice(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    /// How many slots the ring was built with.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Pushes `value` if there is a free slot the producer can lock now.
    ///
    /// The value is stored, the slot lock dropped, and only then is the tail published.
    pub fn try_push(&self, value: T) -> Result<(), T> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.slots.len() {
            return Err(value);
        }
        let index = tail % self.slots.len();
        let mut guard = match self.slots[index].try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(value),
        };
        *guard = Some(value);
        drop(guard);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Pops the oldest value, or `None` when the ring is empty or the slot is busy.
    pub fn try_pop(&self) -> Option<T> {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let index = head % self.slots.len();
        let mut guard = match self.slots[index].try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let value = guard.take();
        drop(guard);
        if value.is_some() {
            self.head.store(head.wrapping_add(1), Ordering::Release);
        }
        value
    }
}

/// A value published by the game thread and read by the callback.
///
/// [`GraphSwap::load`] clones an `Arc` (a reference-count update, not a heap allocation) under
/// a try-read. [`GraphSwap::release`] queues that clone for [`GraphSwap::reclaim`]. The callback
/// must not drop the `Arc`: a full retire queue hands it back so the caller can hold it.
#[derive(Debug)]
pub struct GraphSwap<T> {
    current: RwLock<Arc<T>>,
    retire_tx: SyncSender<Arc<T>>,
    retire_rx: Mutex<Receiver<Arc<T>>>,
}

impl<T: Send + Sync> GraphSwap<T> {
    /// A swap holding `initial`. The lock and the retire queue are created here.
    pub fn new(initial: T) -> Self {
        let (retire_tx, retire_rx) = sync_channel(32);
        let current = RwLock::new(Arc::new(initial));
        drop(current.write().unwrap_or_else(PoisonError::into_inner));
        drop(current.read().unwrap_or_else(PoisonError::into_inner));
        let retire_rx = Mutex::new(retire_rx);
        drop(lock_mutex(&retire_rx));
        Self {
            current,
            retire_tx,
            retire_rx,
        }
    }

    /// Replaces the published value. The previous `Arc` is dropped on this thread.
    pub fn publish(&self, value: T) {
        let fresh = Arc::new(value);
        let old = {
            let mut guard = self.current.write().unwrap_or_else(PoisonError::into_inner);
            std::mem::replace(&mut *guard, fresh)
        };
        drop(old);
    }

    /// The published value, or `None` when the game thread holds the write lock.
    ///
    /// A miss counts a miss and a fade. The returned `Arc` must be passed to [`GraphSwap::release`]
    /// or kept until the callback has left: dropping it frees the allocation when it is the last
    /// clone.
    pub fn load(&self) -> Option<Arc<T>> {
        match self.current.try_read() {
            Ok(guard) => Some(Arc::clone(&guard)),
            Err(TryLockError::Poisoned(poisoned)) => Some(Arc::clone(&poisoned.into_inner())),
            Err(TryLockError::WouldBlock) => {
                note_miss();
                note_fade();
                None
            }
        }
    }

    /// Queues `held` for the game thread. On a full or disconnected queue, returns it.
    pub fn release(&self, held: Arc<T>) -> Result<(), Arc<T>> {
        match self.retire_tx.try_send(held) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(value) | TrySendError::Disconnected(value)) => Err(value),
        }
    }

    /// Drops every retired value. Call this on the game thread.
    pub fn reclaim(&self) -> usize {
        let guard = lock_mutex(&self.retire_rx);
        let mut dropped = 0;
        while guard.try_recv().is_ok() {
            dropped += 1;
        }
        dropped
    }

    /// Holds the write lock so a callback [`GraphSwap::load`] misses until the guard drops.
    pub fn write_lock(&self) -> RwLockWriteGuard<'_, Arc<T>> {
        self.current.write().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    fn spin_until(flag: &AtomicBool) {
        while !flag.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
    }

    fn assert_fade(from_left: f32, from_right: f32, frames: &[Frame]) {
        assert!(frames.len() >= 2, "a fade block has more than one frame");
        let mut prev_left = from_left;
        let mut prev_right = from_right;
        let denom = frames.len() as f32;
        let limit = from_left.abs().max(from_right.abs()) / denom + 1.0e-4;
        for (i, frame) in frames.iter().enumerate() {
            let step = (frame.left - prev_left)
                .abs()
                .max((frame.right - prev_right).abs());
            assert!(step <= limit, "step {step} at {i} exceeds {limit}");
            prev_left = frame.left;
            prev_right = frame.right;
        }
        assert!(
            frames[0].left.abs() > from_left.abs() * 0.5 || from_left.abs() < 1.0e-3,
            "the fade starts near the last good sample"
        );
        let end = frames[frames.len() - 1];
        assert!(end.left.abs() < 0.05, "fade ends near silence, left {}", end.left);
        assert!(
            end.right.abs() < 0.05,
            "fade ends near silence, right {}",
            end.right
        );
    }

    #[test]
    fn try_slot_miss_on_this_thread_fades_and_returns() {
        let slot = TrySlot::new(LastBlock::from_samples(0.8, -0.4));
        let guard = slot.lock();
        let before = rt_stats();
        assert!(slot.try_with(|block| *block).is_none());
        let mut out = vec![Frame::ZERO; 32];
        let mut last = LastBlock::from_samples(0.8, -0.4);
        last.fade_into(&mut out);
        assert_fade(0.8, -0.4, &out);
        let after = rt_stats();
        assert!(after.misses > before.misses);
        assert!(after.fades > before.fades);
        drop(guard);
        assert!(slot.try_with(|block| block.left).is_some());
    }

    #[test]
    fn try_slot_miss_on_another_thread_fades_and_returns() {
        let slot = Arc::new(TrySlot::new(0u32));
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let slot_holder = Arc::clone(&slot);
        let entered_holder = Arc::clone(&entered);
        let release_holder = Arc::clone(&release);
        let holder = thread::spawn(move || {
            let guard = slot_holder.lock();
            entered_holder.store(true, Ordering::Release);
            spin_until(&release_holder);
            drop(guard);
        });
        spin_until(&entered);
        let before = rt_stats();
        assert!(slot.try_with(|value| *value).is_none());
        let mut out = vec![Frame::ZERO; 32];
        LastBlock::from_samples(0.8, 0.8).fade_into(&mut out);
        assert_fade(0.8, 0.8, &out);
        assert!(rt_stats().misses > before.misses);
        release.store(true, Ordering::Release);
        holder.join().expect("holder thread");
    }

    #[test]
    fn graph_swap_miss_fades_while_the_write_lock_is_held() {
        let swap = GraphSwap::new(0.8f32);
        let guard = swap.write_lock();
        let before = rt_stats();
        assert!(swap.load().is_none());
        let mut out = vec![
            Frame {
                left: 0.8,
                right: 0.8
            };
            32
        ];
        let mut last = LastBlock::from_samples(0.8, 0.8);
        last.fade_into(&mut out);
        assert_fade(0.8, 0.8, &out);
        assert!(out[0].left < 0.8, "the fade leaves the held sample");
        assert!(rt_stats().misses > before.misses);
        assert!(rt_stats().fades > before.fades);
        drop(guard);
        let loaded = swap.load().expect("the lock is free");
        assert_eq!(*loaded, 0.8);
        assert!(swap.release(loaded).is_ok());
        assert_eq!(swap.reclaim(), 1);
    }

    #[test]
    fn graph_swap_miss_on_another_thread_returns() {
        let swap = Arc::new(GraphSwap::new(1.0f32));
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let swap_holder = Arc::clone(&swap);
        let entered_holder = Arc::clone(&entered);
        let release_holder = Arc::clone(&release);
        let holder = thread::spawn(move || {
            let guard = swap_holder.write_lock();
            entered_holder.store(true, Ordering::Release);
            spin_until(&release_holder);
            drop(guard);
        });
        spin_until(&entered);
        let before = rt_stats();
        assert!(swap.load().is_none());
        assert!(rt_stats().misses > before.misses);
        release.store(true, Ordering::Release);
        holder.join().expect("holder thread");
        swap.publish(0.25);
        let loaded = swap.load().expect("published");
        assert_eq!(*loaded, 0.25);
        assert!(swap.release(loaded).is_ok());
    }

    #[test]
    fn ring_delivers_in_order_and_refuses_a_full_push() {
        let ring = SpscRing::new(2);
        assert!(ring.try_push(1).is_ok());
        assert!(ring.try_push(2).is_ok());
        assert!(matches!(ring.try_push(3), Err(3)));
        assert_eq!(ring.try_pop(), Some(1));
        assert_eq!(ring.try_pop(), Some(2));
        assert_eq!(ring.try_pop(), None);
        assert!(ring.try_push(4).is_ok());
        assert_eq!(ring.try_pop(), Some(4));
    }

    #[test]
    fn callback_scope_counts_allocations_only_while_entered() {
        let before = rt_stats();
        note_alloc();
        {
            let _scope = CallbackScope::enter();
            note_alloc();
            note_alloc();
            let inside = rt_stats();
            assert!(inside.callbacks > before.callbacks);
            assert!(inside.callback_allocs >= before.callback_allocs + 2);
        }
        let after = rt_stats().callback_allocs;
        note_alloc();
        assert_eq!(rt_stats().callback_allocs, after);
    }

    #[test]
    fn a_second_miss_stays_silent() {
        let mut last = LastBlock::from_samples(0.5, -0.5);
        let mut out = vec![Frame::ZERO; 16];
        last.fade_into(&mut out);
        assert!(out.last().expect("block").left.abs() < 0.05);
        let mut again = vec![
            Frame {
                left: 1.0,
                right: 1.0
            };
            16
        ];
        last.fade_into(&mut again);
        assert!(
            again
                .iter()
                .all(|frame| frame.left.abs() < 1.0e-5 && frame.right.abs() < 1.0e-5)
        );
    }
}
