// SPDX-License-Identifier: MPL-2.0
//! Bounded re-simulation from any recorded input boundary (ADR-17317).

use std::fmt;

use super::{DetInputSim, InputLog, ReplayError, TickInputs, check_log_identity};
use crate::hash::{self, Divergence, FloatRule, SystemHashes, SystemRing, TraceRow};
use crate::state::{self, DetReadLimits};

/// Re-run the game's Strict step on a private state restored from a checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resim {
    /// Maximum inputs to consume, including a step that diverges. Must be positive.
    pub window_ticks: u64,
}

/// All the systems that differed at the earliest differing tick, in registration order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResimReport {
    /// The checkpoint's tick, also the first input consumed.
    pub start_tick: u64,
    /// Calls to the step callback, including the first disagreement.
    pub ticks_run: u64,
    /// Last tick that matched, or `None` if the very first step diverged.
    pub last_agreed: Option<u64>,
    /// Every split at that tick, empty for a clean window.
    pub systems: Vec<Divergence>,
    /// Recorded and recomputed words for that tick, absent for a clean window.
    pub desync_report: Option<String>,
}

impl ResimReport {
    /// The earliest differing tick, or `None` when all steps matched.
    pub fn first_diverging_tick(&self) -> Option<u64> {
        self.systems.first().map(|d| d.first_tick)
    }
}

/// A window that cannot establish agreement or a first difference.
#[derive(Debug)]
pub enum ResimError {
    /// The recording or snapshot could not be read for this game.
    Replay(ReplayError),
    /// Zero budget or no input at the checkpoint boundary.
    BadWindow(u64),
    /// The reference has no system vector at this tick.
    MissingHashes(u64),
    /// A serializer failed during a fold at this tick.
    PartialHashes(u64),
    /// The registered hook supports only whole-log replay.
    Unsupported,
}

impl From<ReplayError> for ResimError {
    fn from(error: ReplayError) -> Self {
        Self::Replay(error)
    }
}

impl ResimError {
    /// Stable error code for tooling. Replay and codec errors keep their own codes.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Replay(error) => error.code(),
            Self::BadWindow(_) => "bad_window",
            Self::MissingHashes(_) => "missing_hashes",
            Self::PartialHashes(_) => "partial_hashes",
            Self::Unsupported => "unsupported_resim",
        }
    }
}

impl fmt::Display for ResimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Replay(error) => error.fmt(f),
            Self::BadWindow(tick) => write!(f, "no replay window at tick {tick}"),
            Self::MissingHashes(tick) => write!(f, "missing system hashes at tick {tick}"),
            Self::PartialHashes(tick) => write!(f, "incomplete system hashes at tick {tick}"),
            Self::Unsupported => f.write_str("this replay hook cannot re-simulate a window"),
        }
    }
}

impl std::error::Error for ResimError {}

impl Resim {
    /// Restore `snapshot` taken immediately before tick T and call `step` on each borrowed
    /// input from T until a split, the end of the log or the tick budget. The callback runs
    /// the game's Strict step exactly once per input. It must obey [`DetInputSim::step`]'s rules.
    ///
    /// Supply a [`SystemRing`] recorded after each step, or `None` for a log containing
    /// canonical system words at every tick. A supplied ring takes precedence even on gaps.
    /// A gap cannot prove where a split began, so it fails before that step. The comparison
    /// covers the system folds independently of the game's wire checksum.
    ///
    /// Restoration uses [`DetReadLimits::DEFAULT`]. The caller's floating-point control
    /// settings are restored on exit. The comparison loop allocates nothing.
    /// Only the terminal diagnostic on a split needs storage beyond the restored state.
    pub fn run<S: DetInputSim<N>, const N: usize>(
        self,
        snapshot: &[u8],
        log: &InputLog<S::Input>,
        ring: Option<&SystemRing<N>>,
        step: impl FnMut(&mut S, &TickInputs<S::Input>),
    ) -> Result<ResimReport, ResimError> {
        self.run_with(snapshot, log, ring, DetReadLimits::DEFAULT, step)
    }

    pub(super) fn run_with<S: DetInputSim<N>, const N: usize>(
        self,
        snapshot: &[u8],
        log: &InputLog<S::Input>,
        ring: Option<&SystemRing<N>>,
        limits: DetReadLimits,
        mut step: impl FnMut(&mut S, &TickInputs<S::Input>),
    ) -> Result<ResimReport, ResimError> {
        let _span = tracing::trace_span!("detsim_resim", window_ticks = self.window_ticks).entered();
        check_log_identity::<S, N>(log.sim_tag(), log.sim_version(), log.system_count())?;
        let _restore = crate::par::RestoreFpEnv(crate::fpu::ensure_default_fp_env());
        let (start_tick, mut sim) = state::restore_with::<S>(snapshot, limits).map_err(ReplayError::from)?;
        let entries = start_tick
            .checked_sub(log.start_tick())
            .and_then(|offset| usize::try_from(offset).ok())
            .and_then(|offset| log.entries().get(offset..))
            .filter(|tail| !tail.is_empty() && self.window_ticks != 0)
            .ok_or(ResimError::BadWindow(start_tick))?;
        let mut rows = ring.map(|ring| ring.rows_from(start_tick));
        let mut report = ResimReport {
            start_tick,
            ticks_run: 0,
            last_agreed: None,
            systems: Vec::new(),
            desync_report: None,
        };

        let count = usize::try_from(self.window_ticks).unwrap_or(usize::MAX);
        for entry in entries.iter().take(count) {
            let tick = start_tick
                .checked_add(report.ticks_run)
                .ok_or(ResimError::BadWindow(start_tick))?;
            if entry.inputs.tick() != tick {
                return Err(ReplayError::TickGap {
                    expected: tick,
                    found: entry.inputs.tick(),
                }
                .into());
            }
            let recorded = if let Some(rows) = &mut rows {
                let (row, partial) = rows
                    .next()
                    .filter(|(row, _)| row.tick == tick)
                    .ok_or(ResimError::MissingHashes(tick))?;
                if partial {
                    return Err(ResimError::PartialHashes(tick));
                }
                row.hashes
            } else {
                let words = entry
                    .hash
                    .systems
                    .as_deref()
                    .ok_or(ResimError::MissingHashes(tick))?;
                SystemHashes {
                    words: words.try_into().map_err(|_| ReplayError::SystemCount {
                        found: words.len() as u32,
                        expected: N as u32,
                    })?,
                }
            };

            step(&mut sim, &entry.inputs);
            report.ticks_run += 1;
            let folded = hash::fold_system_hashes(&sim, FloatRule::Canonical);
            if folded.partial {
                return Err(ResimError::PartialHashes(tick));
            }
            let actual = folded.hashes;
            if actual != recorded {
                report.systems = hash::diverged_systems(
                    &S::SYSTEMS,
                    &[TraceRow {
                        tick,
                        hashes: recorded,
                    }],
                    &[TraceRow { tick, hashes: actual }],
                )
                .systems;
                report.desync_report = Some(hash::desync_report(
                    &S::SYSTEMS,
                    tick,
                    "recorded",
                    &recorded,
                    "resim",
                    &actual,
                ));
                break;
            }
            report.last_agreed = Some(tick);
        }
        Ok(report)
    }
}
