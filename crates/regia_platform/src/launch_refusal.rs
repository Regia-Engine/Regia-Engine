// SPDX-License-Identifier: MPL-2.0
//! Launch refusals: one sentence that says why a start was refused (ADR-16006).
//!
//! A start can be refused because another instance holds the lock, no GPU configuration worked
//! (the start-up ladder in `regia_render::startup_ladder` ran out of rungs), the process may open
//! too few files, or a safe-mode decision stops it. Each host used to print its own line, or
//! nothing; [`LaunchRefusal::report`] writes the same sentence to stderr and, at `ERROR` under the
//! target [`LOG_TARGET`] with the stable code, to the log, so the player, the log reader and an agent
//! reading the log ring all see one reason.

use std::path::PathBuf;

/// The log target of every refusal line.
pub const LOG_TARGET: &str = "regia_platform::launch";

/// The exit status a refused launch ends with (other than the single-instance lock, which keeps
/// `EXIT_ALREADY_RUNNING`).
pub const EXIT_LAUNCH_REFUSED: i32 = 3;

/// Why a launch was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalReason {
    /// Another instance holds the per-user lock (`SingleInstanceLock`).
    InstanceLocked {
        /// The lock file.
        path: PathBuf,
        /// The holder's pid, when known.
        holder: Option<u32>,
        /// Set when the lock file itself could not be opened (no holder found).
        error: Option<String>,
    },
    /// No GPU configuration worked: `detail` lists each tried configuration and its error.
    NoUsableGpu {
        /// What every attempt said, in order.
        detail: String,
    },
    /// The graphics backend the user picked did not start. It is not replaced without a decision
    /// (ADR-16870).
    PickedBackendFailed {
        /// The picked backend's name (`vulkan`, `dx12`, `metal`).
        backend: String,
        /// Why it did not start.
        error: String,
        /// The next safer choice: a backend's name or `auto`.
        offer: String,
    },
    /// The process may open fewer files than the engine needs to start.
    TooFewFileHandles {
        /// The soft `RLIMIT_NOFILE` after the raise.
        soft: u64,
        /// The minimum the engine needs.
        needed: u64,
    },
    /// A safe-mode decision stops this start (for example a repeated crash at start-up with no
    /// window to ask in).
    SafeMode {
        /// The decision, as a sentence.
        detail: String,
    },
}

/// A refused launch: a [`RefusalReason`] and the one-sentence message for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRefusal {
    /// Why.
    pub reason: RefusalReason,
}

impl LaunchRefusal {
    /// A refusal for `reason`.
    #[must_use]
    pub fn new(reason: RefusalReason) -> Self {
        Self { reason }
    }

    /// The stable lowercase code: `instance_locked`, `no_usable_gpu`, `picked_backend_failed`,
    /// `too_few_file_handles` or `safe_mode`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self.reason {
            RefusalReason::InstanceLocked { .. } => "instance_locked",
            RefusalReason::NoUsableGpu { .. } => "no_usable_gpu",
            RefusalReason::PickedBackendFailed { .. } => "picked_backend_failed",
            RefusalReason::TooFewFileHandles { .. } => "too_few_file_handles",
            RefusalReason::SafeMode { .. } => "safe_mode",
        }
    }

    /// The one-line message: what was refused, why, and what the user can do.
    #[must_use]
    pub fn message(&self) -> String {
        let text = match &self.reason {
            RefusalReason::InstanceLocked {
                path,
                error: Some(error),
                ..
            } => format!(
                "cannot start: the single-instance lock {} cannot be opened ({error}); check that its folder is writable",
                path.display()
            ),
            RefusalReason::InstanceLocked {
                path,
                holder,
                error: None,
            } => format!(
                "cannot start: another instance is already running for this user (pid {}, lock {}); close it or wait for it to exit",
                holder.map_or_else(|| "unknown".to_owned(), |p| p.to_string()),
                path.display()
            ),
            RefusalReason::NoUsableGpu { detail } => format!(
                "cannot start: no usable GPU — every graphics configuration failed ({detail}); update the graphics driver or check that a GPU is enabled"
            ),
            RefusalReason::PickedBackendFailed {
                backend,
                error,
                offer,
            } => format!(
                "cannot start: the picked graphics backend `{backend}` failed ({error}); pick `{offer}`, the next safer choice, and start again"
            ),
            RefusalReason::TooFewFileHandles { soft, needed } => format!(
                "cannot start: the open-files limit is {soft}, below the {needed} the engine needs; raise it (ulimit -n {needed}) and start again"
            ),
            RefusalReason::SafeMode { detail } => {
                format!("cannot start: safe mode stopped this start ({detail})")
            }
        };
        // One line in every sink: a multi-line OS error would split the sentence.
        text.replace(['\r', '\n'], " ")
    }

    /// Writes the message to stderr and to the log (`ERROR`, target [`LOG_TARGET`], with the
    /// code). The caller then ends the process ([`EXIT_LAUNCH_REFUSED`]).
    pub fn report(&self) {
        let message = self.message();
        tracing::error!(target: "regia_platform::launch", code = self.code(), "{message}");
        eprintln!("{message}");
    }
}

impl From<crate::SingleInstanceError> for LaunchRefusal {
    fn from(error: crate::SingleInstanceError) -> Self {
        Self::new(match error {
            crate::SingleInstanceError::AlreadyRunning { path, holder } => RefusalReason::InstanceLocked {
                path,
                holder,
                error: None,
            },
            crate::SingleInstanceError::Io { path, message } => RefusalReason::InstanceLocked {
                path,
                holder: None,
                error: Some(message),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_has_its_code_and_one_line() {
        let cases = [
            (
                RefusalReason::InstanceLocked {
                    path: PathBuf::from("/run/user/1000/game.instance.lock"),
                    holder: Some(42),
                    error: None,
                },
                "instance_locked",
                "already running",
            ),
            (
                RefusalReason::NoUsableGpu {
                    detail: "preferred: no adapter\nsoftware: no adapter".into(),
                },
                "no_usable_gpu",
                "no usable GPU",
            ),
            (
                RefusalReason::PickedBackendFailed {
                    backend: "vulkan".into(),
                    error: "no suitable\nadapter".into(),
                    offer: "dx12".into(),
                },
                "picked_backend_failed",
                "pick `dx12`",
            ),
            (
                RefusalReason::TooFewFileHandles {
                    soft: 64,
                    needed: 256,
                },
                "too_few_file_handles",
                "open-files limit is 64",
            ),
            (
                RefusalReason::SafeMode {
                    detail: "repeated crash at start".into(),
                },
                "safe_mode",
                "safe mode",
            ),
        ];
        for (reason, code, needle) in cases {
            let refusal = LaunchRefusal::new(reason);
            assert_eq!(refusal.code(), code);
            let message = refusal.message();
            assert!(message.contains(needle), "{message}");
            assert!(message.starts_with("cannot start: "), "{message}");
            assert!(!message.contains('\n'), "{message}");
        }
    }
}
