// SPDX-License-Identifier: MPL-2.0
//! The shared switch of a process's playtest recorder: the agent's `net.telemetry_*` methods
//! start, stop, flush and mark through it, and the host loop that owns the counters (the server
//! host, a relay loop, a client app) records through it.
//!
//! The recorder lives behind a mutex; an atomic flag lets the host skip the lock entirely while
//! no recorder runs, so an idle control costs one relaxed load per tick.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[cfg(feature = "ecs")]
use regia_ecs::prelude::*;

use super::format::{EventKind, Role};
use super::recorder::{ClientRecorder, RecorderStatus, RelayRecorder, ServerRecorder, clip_note};
use super::ring::RingConfig;

/// The recorder of one role.
#[derive(Debug)]
pub enum AnyRecorder {
    /// A game server's recorder.
    Server(ServerRecorder),
    /// A relay's recorder.
    Relay(RelayRecorder),
    /// A client's recorder.
    Client(ClientRecorder),
}

impl AnyRecorder {
    /// A recorder of `role` writing into `config`.
    pub fn new(role: Role, config: RingConfig) -> Self {
        match role {
            Role::Server => Self::Server(ServerRecorder::new(config)),
            Role::Relay => Self::Relay(RelayRecorder::new(config)),
            Role::Client => Self::Client(ClientRecorder::new(config)),
        }
    }

    /// The recorder's status.
    pub fn status(&self) -> RecorderStatus {
        match self {
            Self::Server(r) => r.status(),
            Self::Relay(r) => r.status(),
            Self::Client(r) => r.status(),
        }
    }

    /// Pushes buffered bytes to the operating system.
    pub fn flush(&mut self) {
        match self {
            Self::Server(r) => r.flush(),
            Self::Relay(r) => r.flush(),
            Self::Client(r) => r.flush(),
        }
    }

    /// Records an event at `now_ms`.
    pub fn record_event(&mut self, now_ms: u64, kind: EventKind) {
        match self {
            Self::Server(r) => r.record_event(now_ms, kind),
            Self::Relay(r) => r.record_event(now_ms, kind),
            Self::Client(r) => r.record_event(now_ms, kind),
        }
    }
}

#[derive(Debug, Default)]
struct Slot {
    recorder: Option<AnyRecorder>,
    /// The status the last recorder had when it stopped.
    last: Option<RecorderStatus>,
    /// Marks written while running, waiting for the host's clock.
    marks: Vec<String>,
}

#[derive(Debug)]
struct Shared {
    role: Role,
    running: AtomicBool,
    slot: Mutex<Slot>,
}

/// A process's playtest recorder switch. Cloning shares it. See the module docs.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct PlaytestControl {
    shared: Arc<Shared>,
}

/// Most marks held between two host reads.
const MAX_PENDING_MARKS: usize = 64;

impl PlaytestControl {
    /// A stopped control whose recorders have `role`.
    pub fn new(role: Role) -> Self {
        Self {
            shared: Arc::new(Shared {
                role,
                running: AtomicBool::new(false),
                slot: Mutex::new(Slot::default()),
            }),
        }
    }

    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.shared.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The role of the recorders this control starts.
    pub fn role(&self) -> Role {
        self.shared.role
    }

    /// Whether a recorder runs (one relaxed atomic load).
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Relaxed)
    }

    /// Starts a recorder writing into `config`, closing a running one first; the new recorder's
    /// status. Writes local files only.
    pub fn start(&self, config: RingConfig) -> RecorderStatus {
        let recorder = AnyRecorder::new(self.shared.role, config);
        let status = recorder.status();
        let mut slot = self.slot();
        if let Some(mut old) = slot.recorder.replace(recorder) {
            old.flush();
            slot.last = Some(old.status());
        }
        slot.marks.clear();
        self.shared.running.store(true, Ordering::Relaxed);
        status
    }

    /// Stops the recorder and closes its file; its final status, or `None` when none ran.
    pub fn stop(&self) -> Option<RecorderStatus> {
        let mut slot = self.slot();
        self.shared.running.store(false, Ordering::Relaxed);
        let mut old = slot.recorder.take()?;
        old.flush();
        let status = old.status();
        drop(old);
        slot.last = Some(status.clone());
        slot.marks.clear();
        Some(status)
    }

    /// Pushes the running recorder's bytes to disk; its status, or `None` when none runs.
    pub fn flush(&self) -> Option<RecorderStatus> {
        let mut slot = self.slot();
        let recorder = slot.recorder.as_mut()?;
        recorder.flush();
        Some(recorder.status())
    }

    /// The running recorder's status, or `None` when none runs.
    pub fn status(&self) -> Option<RecorderStatus> {
        self.slot().recorder.as_ref().map(AnyRecorder::status)
    }

    /// The status the last stopped recorder had.
    pub fn last_stopped(&self) -> Option<RecorderStatus> {
        self.slot().last.clone()
    }

    /// Queues a mark (a note such as "wave 3 starts", cut to
    /// [`MAX_NOTE_BYTES`](super::MAX_NOTE_BYTES)); the host writes it at its next row. `false`
    /// when no recorder runs or 64 marks wait already.
    pub fn mark(&self, text: &str) -> bool {
        let mut slot = self.slot();
        if slot.recorder.is_none() || slot.marks.len() >= MAX_PENDING_MARKS {
            return false;
        }
        slot.marks.push(clip_note(text));
        true
    }

    /// Runs `f` on the running recorder after writing the queued marks at `now_ms`; `None` when
    /// none runs (checked without the lock first).
    pub fn with<R>(&self, now_ms: u64, f: impl FnOnce(&mut AnyRecorder) -> R) -> Option<R> {
        if !self.is_running() {
            return None;
        }
        let mut slot = self.slot();
        let Slot { recorder, marks, .. } = &mut *slot;
        let recorder = recorder.as_mut()?;
        for text in marks.drain(..) {
            recorder.record_event(now_ms, EventKind::Mark { text });
        }
        Some(f(recorder))
    }

    /// [`Self::with`] for a server recorder.
    pub fn with_server<R>(&self, now_ms: u64, f: impl FnOnce(&mut ServerRecorder) -> R) -> Option<R> {
        self.with(now_ms, |r| match r {
            AnyRecorder::Server(s) => Some(f(s)),
            _ => None,
        })
        .flatten()
    }

    /// [`Self::with`] for a relay recorder.
    pub fn with_relay<R>(&self, now_ms: u64, f: impl FnOnce(&mut RelayRecorder) -> R) -> Option<R> {
        self.with(now_ms, |r| match r {
            AnyRecorder::Relay(s) => Some(f(s)),
            _ => None,
        })
        .flatten()
    }

    /// [`Self::with`] for a client recorder.
    pub fn with_client<R>(&self, now_ms: u64, f: impl FnOnce(&mut ClientRecorder) -> R) -> Option<R> {
        self.with(now_ms, |r| match r {
            AnyRecorder::Client(s) => Some(f(s)),
            _ => None,
        })
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_stop_and_marks_follow_the_switch() {
        let dir = regia_test_utils::unique_temp_dir("playtest-control");
        let control = PlaytestControl::new(Role::Server);
        assert!(!control.is_running());
        assert!(!control.mark("early"));
        assert!(control.with_server(0, |_| ()).is_none());
        control.start(RingConfig::new(&dir));
        assert!(control.is_running());
        assert!(control.mark("wave 3"));
        assert!(
            control.with_relay(0, |_| ()).is_none(),
            "a server control has no relay recorder"
        );
        let events = control.with_server(5, |r| r.status().events);
        assert_eq!(
            events,
            Some(1),
            "the queued mark is written before the closure runs"
        );
        let flushed = control.flush().map(|s| s.events);
        assert_eq!(flushed, Some(1));
        let stopped = control.stop();
        assert!(stopped.is_some());
        assert!(!control.is_running());
        assert_eq!(control.last_stopped(), stopped);
        assert!(control.stop().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
