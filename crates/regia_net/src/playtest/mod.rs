// SPDX-License-Identifier: MPL-2.0
//! Opt-in playtest telemetry: a game server, a relay or a client writes one row per second (and
//! events as they happen) into a bounded ring of local `.rgnt` files, and [`summarize_dir`] turns
//! a folder of them into a per-minute table with the worst minutes.
//!
//! Nothing here sends data anywhere: the files stay on the machine that wrote them until the
//! operator moves them. Addresses and relay session ids are written only as keyed hashes
//! ([`AddrHasher`]); the key is never written, so a file does not reveal who played.
//!
//! The recorders read counters the host already keeps and touch no simulation or wire state, so a
//! run with a recorder on steps and sends exactly what a run without one does.
//!
//! * `format`: the `.rgnt` file layout and its records.
//! * [`ring`]: the bounded file ring.
//! * [`ServerRecorder`], [`RelayRecorder`], [`ClientRecorder`]: the per-role recorders.
//! * [`summary`]: the folder summarizer.
//! * [`PlaytestControl`]: the shared switch the agent's `net.telemetry_*` methods and the host
//!   loop meet at.

mod control;
pub mod format;
mod recorder;
pub mod ring;
pub mod summary;
pub mod tap;

pub use control::{AnyRecorder, PlaytestControl};
pub use format::{EventKind, Record, Role};
pub use recorder::{
    AddrHasher, ClientRecorder, ClientSample, MAX_NOTE_BYTES, MAX_RELAY_SESSION_ROWS, ROW_MS, RecorderStatus,
    RelayRecorder, RelaySessionSample, ServerRecorder, clip_note,
};
pub use ring::{RingConfig, RingWriter};
pub use summary::{Summary, SummaryError, summarize_bytes, summarize_dir};
pub use tap::SessionTap;

#[cfg(test)]
mod tests;
