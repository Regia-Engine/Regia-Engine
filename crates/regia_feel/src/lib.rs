// SPDX-License-Identifier: MPL-2.0
//! Feel comparison of two runs (ADR-14443): a recording format any game can write from its own
//! telemetry, a tolerance spec the game authors, and a deterministic comparison that says which feel
//! number moved, by how much and where.
//!
//! A bitwise golden trace (`regia_detsim::golden`) proves two runs are identical. A new solver, a new
//! integrator or a retuned constant changes the bits on purpose; this crate answers the next question:
//! does the vehicle or character still *feel* the same, within tolerances the game wrote down?
//!
//! - [`Recording`] (`.feelrec`, `docs/formats/feel-recording-v1.md`): line-oriented UTF-8 text, one
//!   `channel <name> <unit>` line per signal and one `row <t> <v>...` line per tick. [`Recorder`]
//!   builds one from per-tick samples.
//! - [`FeelTolerance`] (`.feeltol.ron`, `docs/formats/feel-tolerance-v1.md`): the alignment rule, per
//!   channel sample tolerances and named feel metrics (peak, time to threshold, settling time,
//!   overshoot, integral, mean over a span).
//! - [`compare`](fn@compare) aligns the two recordings, checks every channel and metric and returns a
//!   [`FeelReport`] whose JSON ([`FeelReport::to_json`]) is byte-stable and whose text summary
//!   ([`FeelReport::to_text`]) lists failures first.
//!
//! Everything is deterministic: recordings carry their own time column, no hash container is iterated,
//! output is sorted by name, and the arithmetic is IEEE `+ - * /` and `sqrt` only, which round the same
//! on every target. The crate is a foundation crate: no Regia, ECS, GPU or platform dependency.
//!
//! ```
//! use regia_feel::{Channel, FeelTolerance, Recorder, Unit, compare};
//!
//! let mut rec = Recorder::new(vec![Channel::new("speed", Unit::MetersPerSecond)]);
//! rec.meta("game", "partner-game")?
//!     .meta("scenario", "hover-accel")?
//!     .meta("build", "a1")?
//!     .meta("tick_hz", "60")?;
//! for tick in 0..60 {
//!     rec.push(f64::from(tick) / 60.0, &[f64::from(tick) * 0.5])?;
//! }
//! let before = rec.finish()?;
//! let tol = FeelTolerance::from_ron_str(
//!     r#"(format_version: 1, alignment: SameTicks,
//!         channels: {"speed": (abs: 0.01, rel: 0.0, rms: None)},
//!         metrics: [(name: "top_speed", kind: Peak, channel: "speed", abs: 0.0, rel: 0.02)])"#,
//! )?;
//! let report = compare(&before, &before, &tol)?;
//! assert!(report.pass);
//! # Ok::<(), regia_feel::FeelError>(())
//! ```

mod align;
mod compare;
mod error;
mod json;
mod metrics;
mod recording;
mod report;
mod tolerance;

pub use align::{AlignKind, Aligned, AlignmentUsed, align};
pub use compare::compare;
pub use error::FeelError;
pub use metrics::{
    evaluate_metric, final_value, integral, mean_over, min_value, overshoot, peak, settle_time,
    time_to_threshold,
};
pub use recording::{
    Channel, FEEL_RECORDING_FORMAT, FEEL_RECORDING_FORMAT_VERSION, FEEL_RECORDING_MAGIC, MAX_CHANNELS,
    MAX_LINE_BYTES, MAX_ROWS, REQUIRED_META, Recorder, Recording, Row, Unit,
    feel_recording_migration_sources, feel_recording_schema_fingerprint,
};
pub use report::{
    ChannelReport, FEEL_REPORT_FORMAT, FEEL_REPORT_VERSION, FeelReport, MetricReport, RunSummary,
};
pub use tolerance::{
    Alignment, ChannelTolerance, ChannelTolerances, FEEL_TOLERANCE_FORMAT, FEEL_TOLERANCE_FORMAT_VERSION,
    FeelTolerance, MAX_METRICS, MAX_TOLERANCE_BYTES, MetricKind, MetricSpec,
    feel_tolerance_migration_sources, feel_tolerance_schema_fingerprint,
};
