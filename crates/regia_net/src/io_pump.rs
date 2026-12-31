// SPDX-License-Identifier: MPL-2.0
//! Frame-independent network I/O pump for clients and listen hosts (ADR-17190).
//!
//! When socket receive, transport acknowledgments, `MAX_STREAM_DATA` flow-control credit grants,
//! state-channel acknowledgments, and unacknowledged input redundancy run only once per rendered
//! frame, a 10-20 fps or hitching client stalls every one of those signals for 50-250 ms.
//!
//! This module decouples network I/O from the render loop on a fixed cadence:
//!
//! * [`IoPumpConfig`] configures the pump interval (default [`DEFAULT_IO_PUMP_INTERVAL_MS`] = 16 ms,
//!   about 60 Hz), the bounded state-ack lookahead ([`MAX_PUMP_ACK_AHEAD_TICKS`]), and the stall
//!   input resend cap ([`MAX_STALL_INPUT_RESENDS`]).
//! * [`ClientIoHandle`] wraps a [`crate::NetClient`] for direct (ECS-free) games so receive,
//!   transport ACKs, `MAX_STREAM_DATA` credits, and unacknowledged input resends run on either a
//!   native background thread ([`ClientIoHandle::spawn`]) or a deterministic manual pump
//!   ([`ClientIoHandle::manual`]).
//! * `IoPumpThread` (internal) drives both [`ClientIoHandle`] and `NetLink` on native wall-clock
//!   sessions, waking via a condition variable so teardown joins immediately without sleeping out
//!   an interval. On `wasm32`, manual clocks, and capture replays no background thread is spawned.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::client::NetClient;
use crate::payload::NetGame;
use crate::socket::DatagramSocket;

/// Default interval between network I/O pump ticks, milliseconds (~60 Hz).
pub const DEFAULT_IO_PUMP_INTERVAL_MS: u64 = 16;

/// Maximum server ticks ahead of the client's last applied tick that the I/O pump may
/// pre-acknowledge buffered in-order state frames (400 ms at 60 Hz). Bounds ack-ahead so a
/// permanently wedged render thread cannot keep acknowledging state indefinitely.
pub const MAX_PUMP_ACK_AHEAD_TICKS: u32 = 24;

/// Maximum redundant resends of the latest unacknowledged input bundle the I/O pump emits while
/// the render loop has produced no newer input.
pub const MAX_STALL_INPUT_RESENDS: u32 = 4;

/// Configuration for frame-independent network I/O pumping (ADR-17190).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IoPumpConfig {
    /// Fixed cadence between I/O pump ticks, milliseconds (`0` disables background threading).
    pub interval_ms: u64,
    /// Maximum server ticks ahead of the last applied tick that buffered in-order state frames
    /// may be acknowledged by the pump.
    pub max_ack_ahead_ticks: u32,
    /// Maximum redundant resends of the latest unacknowledged input while no newer input arrives.
    pub max_stall_input_resends: u32,
}

impl Default for IoPumpConfig {
    fn default() -> Self {
        Self {
            interval_ms: DEFAULT_IO_PUMP_INTERVAL_MS,
            max_ack_ahead_ticks: MAX_PUMP_ACK_AHEAD_TICKS,
            max_stall_input_resends: MAX_STALL_INPUT_RESENDS,
        }
    }
}

/// Counters recorded by a frame-independent network I/O pump (ADR-17190).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoPumpStats {
    /// Total I/O pump iterations executed.
    pub pumps: u64,
    /// In-order state acknowledgment frames emitted directly by the pump.
    pub state_acks_sent: u64,
    /// Unacknowledged input redundancy resends emitted during frame stalls.
    pub input_resends: u64,
    /// Stale catch-up input frames dropped because a newer frame in the same flush covered them.
    pub catchup_inputs_coalesced: u64,
    /// Duplicate catch-up state acknowledgment frames dropped in the same flush.
    pub catchup_acks_coalesced: u64,
}

/// Background thread driving a closure at a fixed millisecond cadence (native targets only).
///
/// Uses a `Condvar` wait so [`IoPumpThread::stop`] and `Drop` wake and join immediately.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct IoPumpThread {
    signal: Arc<(Mutex<bool>, std::sync::Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl IoPumpThread {
    /// Spawns a background pump thread calling `step(elapsed_ms)` every `interval_ms`.
    /// Returns `None` if `interval_ms == 0` or the OS refuses thread creation.
    pub(crate) fn spawn(
        interval_ms: u64,
        started: std::time::Instant,
        mut step: impl FnMut(u64) + Send + 'static,
    ) -> Option<Self> {
        if interval_ms == 0 {
            return None;
        }
        let signal = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let worker_signal = Arc::clone(&signal);
        let period = std::time::Duration::from_millis(interval_ms.max(1));
        let handle = std::thread::Builder::new()
            .name("regia-net-io".into())
            .spawn(move || {
                let (lock, cvar) = &*worker_signal;
                let mut stopped = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*stopped {
                    let (guard, _) = cvar
                        .wait_timeout(stopped, period)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    step(now_ms);
                    stopped = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            })
            .ok()?;
        Some(Self {
            signal,
            handle: Some(handle),
        })
    }

    /// Signals the worker thread to exit and waits for it to join.
    pub(crate) fn stop(&mut self) {
        {
            let (lock, cvar) = &*self.signal;
            let mut stopped = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for IoPumpThread {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Frame-independent I/O handle around an ECS-free [`NetClient`] (ADR-17190).
///
/// Games that drive [`NetClient`] directly outside an ECS app can use [`Self::spawn`] to pump
/// socket receive, transport ACKs, `MAX_STREAM_DATA` flow-control credits, and unacknowledged
/// input redundancy on a fixed-cadence background thread while sampling inputs and rendering on
/// the main thread, or [`Self::manual`] to drive the exact same pump deterministically in tests.
pub struct ClientIoHandle<G: NetGame, S: DatagramSocket + Send + 'static> {
    // Declared before `client` so automatic drop order stops and joins the worker thread before
    // dropping the shared client handle.
    #[cfg(not(target_arch = "wasm32"))]
    thread: Option<IoPumpThread>,
    client: Arc<Mutex<NetClient<G, S>>>,
    config: IoPumpConfig,
}

impl<G: NetGame, S: DatagramSocket + Send + 'static> ClientIoHandle<G, S>
where
    G::Message: Send + 'static,
    G::Input: Send + 'static,
    G::JoinData: Send + 'static,
{
    /// Starts a fixed-cadence background I/O thread for `client` on native targets when
    /// `config.interval_ms > 0`. On `wasm32`, behaves identically to [`Self::manual`].
    #[must_use]
    pub fn spawn(client: NetClient<G, S>, config: IoPumpConfig) -> Self {
        let shared = Arc::new(Mutex::new(client));
        #[cfg(not(target_arch = "wasm32"))]
        let thread = {
            let worker = Arc::clone(&shared);
            let cfg = config;
            // What the thread's clock, which starts at zero, lacks to the client's. It follows the
            // game's clock forward, so time goes on for the client while the game stalls.
            let mut behind = 0u64;
            IoPumpThread::spawn(config.interval_ms, std::time::Instant::now(), move |elapsed_ms| {
                let mut guard = worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                behind = behind.max(guard.now_ms().saturating_sub(elapsed_ms));
                guard.pump_io_with(elapsed_ms.saturating_add(behind), cfg);
            })
        };
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            thread,
            client: shared,
            config,
        }
    }

    /// Creates a handle with no background thread; the caller drives [`Self::pump_at`] explicitly.
    #[must_use]
    pub fn manual(client: NetClient<G, S>, config: IoPumpConfig) -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            thread: None,
            client: Arc::new(Mutex::new(client)),
            config,
        }
    }

    /// Runs one network I/O pump iteration at `now_ms` (receive, transport ACKs, `MAX_STREAM_DATA`
    /// credit grants, bounded unacknowledged input resend, and flush).
    pub fn pump_at(&self, now_ms: u64) {
        let mut guard = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pump_io_with(now_ms, self.config);
    }

    /// Runs `f` with exclusive access to the underlying [`NetClient`].
    pub fn with_client<R>(&self, f: impl FnOnce(&mut NetClient<G, S>) -> R) -> R {
        let mut guard = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard)
    }

    /// The pump configuration.
    #[must_use]
    pub fn config(&self) -> IoPumpConfig {
        self.config
    }

    /// Stops any background I/O thread. Idempotent.
    pub fn stop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(mut thread) = self.thread.take() {
            thread.stop();
        }
    }

    /// Stops any background I/O thread and returns the owned [`NetClient`].
    pub fn into_client(mut self) -> Option<NetClient<G, S>> {
        self.stop();
        Arc::into_inner(self.client)
            .map(|m| m.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}
