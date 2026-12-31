// SPDX-License-Identifier: MPL-2.0
//! The open-files limit at start (ADR-16006).
//!
//! A project opens many files at once (asset packs, the shader and pipeline caches, log sinks, the
//! content store), and the default soft `RLIMIT_NOFILE` (1024 on most Linux distributions, 256 on
//! macOS) is far below the hard limit the user may raise to without privileges. [`raise_soft_limit`]
//! moves the soft limit to `min(hard, target)` on Linux, macOS and FreeBSD; it never lowers it. On
//! Windows (no per-process descriptor limit of that kind), Android (the app may not raise it), iOS and
//! the web it does nothing and says [`OpenFilesOutcome::Unsupported`]. The per-OS call sits behind
//! the platform seam (`platform/unix/open_files.rs`).

/// The soft limit the engine asks for at start.
pub const DEFAULT_TARGET: u64 = 8192;

/// Below this many descriptors after the raise, a launch is refused
/// ([`crate::launch_refusal::RefusalReason::TooFewFileHandles`]): the engine's own start-up opens
/// more than this before the first frame.
pub const MINIMUM_OPEN_FILES: u64 = 256;

/// What [`raise_soft_limit`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenFilesOutcome {
    /// The soft limit moved from `from` to `to`; `hard` is the unchanged hard limit
    /// (`u64::MAX` for unlimited).
    Raised {
        /// Soft limit before.
        from: u64,
        /// Soft limit now.
        to: u64,
        /// The hard limit.
        hard: u64,
    },
    /// The soft limit was already at or above `min(hard, target)`.
    AlreadyEnough {
        /// The soft limit.
        soft: u64,
        /// The hard limit.
        hard: u64,
    },
    /// The OS refused the query or the raise; `soft` and `hard` are what it reported (0 when the
    /// query itself failed).
    Failed {
        /// The soft limit.
        soft: u64,
        /// The hard limit.
        hard: u64,
        /// The OS error.
        error: String,
    },
    /// This platform has no such limit to raise.
    Unsupported,
}

impl OpenFilesOutcome {
    /// The soft limit after the call, where the platform has one.
    #[must_use]
    pub fn soft(&self) -> Option<u64> {
        match self {
            Self::Raised { to, .. } => Some(*to),
            Self::AlreadyEnough { soft, .. } | Self::Failed { soft, .. } => Some(*soft),
            Self::Unsupported => None,
        }
    }

    /// A short label for logs and the agent's `startup.report`: `raised`, `already_enough`,
    /// `failed` or `unsupported`.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Raised { .. } => "raised",
            Self::AlreadyEnough { .. } => "already_enough",
            Self::Failed { .. } => "failed",
            Self::Unsupported => "unsupported",
        }
    }

    /// The launch refusal this outcome calls for: a soft limit known to be below
    /// [`MINIMUM_OPEN_FILES`]. A failed query (soft 0) refuses nothing: the limit is unknown.
    #[must_use]
    pub fn refusal(&self) -> Option<crate::launch_refusal::LaunchRefusal> {
        let soft = self.soft()?;
        (soft != 0 && soft < MINIMUM_OPEN_FILES).then(|| {
            crate::launch_refusal::LaunchRefusal::new(
                crate::launch_refusal::RefusalReason::TooFewFileHandles {
                    soft,
                    needed: MINIMUM_OPEN_FILES,
                },
            )
        })
    }
}

/// The soft limit to set for `soft` and `hard` (`u64::MAX` = unlimited) when asking for
/// `target`: `min(hard, target)`, or `None` when the soft limit is already there or above.
#[must_use]
pub fn planned_soft_limit(soft: u64, hard: u64, target: u64) -> Option<u64> {
    let wanted = hard.min(target);
    (wanted > soft).then_some(wanted)
}

/// Raises the soft open-files limit toward `min(hard, target)` (module docs). Never lowers it.
pub fn raise_soft_limit(target: u64) -> OpenFilesOutcome {
    crate::platform::raise_open_files_limit(target)
}

static LAST: std::sync::Mutex<Option<OpenFilesOutcome>> = std::sync::Mutex::new(None);

/// [`raise_soft_limit`] with [`DEFAULT_TARGET`], logged, and kept for [`last_outcome`]. The
/// start-up call of `PlatformPlugin` and the editor.
pub fn raise_at_start() -> OpenFilesOutcome {
    // Once per process: a host that also adds the platform plugin keeps the first outcome.
    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(outcome) = last.as_ref() {
        return outcome.clone();
    }
    let outcome = raise_soft_limit(DEFAULT_TARGET);
    match &outcome {
        OpenFilesOutcome::Raised { from, to, hard } => tracing::info!(
            target: "regia_platform",
            "open-files limit raised from {from} to {to} (hard limit {hard})"
        ),
        OpenFilesOutcome::AlreadyEnough { soft, hard } => {
            tracing::debug!(target: "regia_platform", "open-files limit {soft} (hard {hard}) needs no raise");
        }
        OpenFilesOutcome::Failed { soft, hard, error } => tracing::warn!(
            target: "regia_platform",
            "cannot raise the open-files limit (soft {soft}, hard {hard}): {error}"
        ),
        OpenFilesOutcome::Unsupported => {}
    }
    *last = Some(outcome.clone());
    outcome
}

/// What the last [`raise_at_start`] did in this process (`None` before it ran).
#[must_use]
pub fn last_outcome() -> Option<OpenFilesOutcome> {
    LAST.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_soft_limit_below_the_minimum_is_a_refusal_and_an_unknown_one_is_not() {
        let low = OpenFilesOutcome::AlreadyEnough { soft: 64, hard: 64 };
        let refusal = low.refusal().map(|r| r.code());
        assert_eq!(refusal, Some("too_few_file_handles"));
        assert!(
            OpenFilesOutcome::AlreadyEnough {
                soft: 1024,
                hard: 1024
            }
            .refusal()
            .is_none()
        );
        assert!(
            OpenFilesOutcome::Failed {
                soft: 0,
                hard: 0,
                error: "x".into()
            }
            .refusal()
            .is_none()
        );
        assert!(OpenFilesOutcome::Unsupported.refusal().is_none());
    }
}
