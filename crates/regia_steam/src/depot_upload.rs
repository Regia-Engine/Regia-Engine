// SPDX-License-Identifier: MPL-2.0
//! Attempt bound for a Steam depot upload (`regia steam upload`).
//!
//! The caller injects a [`SteamUploadBackend`]. This module does not read Steam
//! credentials, spawn `steamcmd`, or share code with the release uploader.

use thiserror::Error;

/// Hard ceiling on [`SteamUploadRetries`]. A larger flag is refused.
pub const STEAM_UPLOAD_RETRY_MAX: u32 = 8;

/// How many times a depot upload may call the backend, including the first call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteamUploadRetries {
    attempts: u32,
}

impl SteamUploadRetries {
    /// One steamcmd run. Matches an upload that does not pass `--retries`.
    pub const DEFAULT_ATTEMPTS: u32 = 1;

    /// `attempts` is the total number of backend calls allowed.
    ///
    /// `0` and any value above [`STEAM_UPLOAD_RETRY_MAX`] are refused. Nothing
    /// is called in that case.
    pub fn try_new(attempts: u32) -> Result<Self, SteamUploadRetryError> {
        if attempts == 0 || attempts > STEAM_UPLOAD_RETRY_MAX {
            return Err(SteamUploadRetryError::InvalidBound {
                requested: attempts,
                max: STEAM_UPLOAD_RETRY_MAX,
            });
        }
        Ok(Self { attempts })
    }

    /// The attempt budget, including the first call.
    pub fn attempts(self) -> u32 {
        self.attempts
    }
}

/// What one backend call did. The backend does not decide whether to try again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteamUploadOutcome {
    /// The depot build was accepted.
    Accepted,
    /// A failure that may succeed on a later call (network, steamcmd busy).
    Transient {
        /// Short reason, with no credentials.
        detail: String,
    },
    /// A failure that repeating the same call will not fix.
    Permanent {
        /// Short reason, with no credentials.
        detail: String,
    },
    /// The operator cancelled the upload.
    Cancelled,
}

/// Injected depot uploader. `attempt` may stage work. [`SteamUploadBackend::commit`]
/// runs only after [`SteamUploadOutcome::Accepted`]. [`SteamUploadBackend::rollback`]
/// runs when that attempt does not commit, including between transient failures.
pub trait SteamUploadBackend {
    /// One upload attempt.
    fn attempt(&mut self) -> SteamUploadOutcome;
    /// Keep the accepted build. Called once, after `Accepted`.
    fn commit(&mut self);
    /// Drop anything `attempt` staged. Not called after `commit`.
    fn rollback(&mut self);
}

/// A finished upload. `attempts` counts backend calls, including the successful one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteamUploadReceipt {
    /// Backend calls made, including the successful one.
    pub attempts: u32,
}

/// Why a depot upload stopped without an accepted build.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SteamUploadRetryError {
    /// The attempt bound was `0` or above [`STEAM_UPLOAD_RETRY_MAX`].
    #[error("steam_upload_retries_invalid: attempt bound must be 1..={max}, got {requested}")]
    InvalidBound {
        /// The value that was refused.
        requested: u32,
        /// [`STEAM_UPLOAD_RETRY_MAX`].
        max: u32,
    },
    /// The backend rejected the build. No further attempts.
    #[error("steam_upload_permanent: depot upload rejected ({detail}); attempts {attempts}")]
    Permanent {
        /// Calls made, including the rejecting one.
        attempts: u32,
        /// Backend detail, with no credentials.
        detail: String,
    },
    /// The operator cancelled. No further attempts.
    #[error("steam_upload_cancelled: depot upload cancelled; attempts {attempts}")]
    Cancelled {
        /// Calls made, including the cancelled one.
        attempts: u32,
    },
    /// Every call was transient and the bound was spent.
    #[error("steam_upload_retry_limit: {attempts} transient attempts spent ({detail})")]
    RetryLimit {
        /// Calls made. Equals the bound.
        attempts: u32,
        /// Detail from the last transient call.
        detail: String,
    },
}

impl SteamUploadRetryError {
    /// Stable error code: lowercase ASCII, digits and `_`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidBound { .. } => "steam_upload_retries_invalid",
            Self::Permanent { .. } => "steam_upload_permanent",
            Self::Cancelled { .. } => "steam_upload_cancelled",
            Self::RetryLimit { .. } => "steam_upload_retry_limit",
        }
    }
}

/// Numeric status of one steamcmd process.
///
/// The caller splits the platform exit status. This type has no process spawn
/// and no credential fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteamcmdExit {
    /// `ExitStatus::success`.
    pub success: bool,
    /// Process exit code, when the OS reported one.
    pub code: Option<i32>,
    /// Signal number, when the process was killed by a signal.
    pub signal: Option<i32>,
}

/// Maps a steamcmd status onto an upload outcome.
///
/// Success is accepted. An interrupt (signal 2 or 15, exit 130 or 143, or the
/// Windows control-C status `0xC000013A`) is cancelled. Exit 1 is a rejected
/// build and is not retried. Any other failure is transient.
pub fn classify_steamcmd_exit(exit: SteamcmdExit) -> SteamUploadOutcome {
    if exit.success {
        return SteamUploadOutcome::Accepted;
    }
    // NTSTATUS STATUS_CONTROL_C_EXIT.
    const CONTROL_C: i32 = 0xC000_013Au32 as i32;
    if matches!(exit.signal, Some(2 | 15)) || matches!(exit.code, Some(130 | 143 | CONTROL_C)) {
        return SteamUploadOutcome::Cancelled;
    }
    if exit.code == Some(1) {
        return SteamUploadOutcome::Permanent {
            detail: "steamcmd exited 1".to_string(),
        };
    }
    let detail = match (exit.code, exit.signal) {
        (Some(code), _) => format!("steamcmd exited {code}"),
        (None, Some(signal)) => format!("steamcmd signal {signal}"),
        (None, None) => "steamcmd failed without a status".to_string(),
    };
    SteamUploadOutcome::Transient { detail }
}

fn nonempty(detail: String) -> String {
    if detail.is_empty() {
        "transient".to_string()
    } else {
        detail
    }
}

/// Runs `backend` under `retries`.
///
/// `Accepted` commits and stops. `Permanent` and `Cancelled` roll the staged
/// work back and stop, even when attempts remain. `Transient` rolls back and
/// tries again until the bound is spent, then returns
/// [`SteamUploadRetryError::RetryLimit`]. The number of `attempt` calls is
/// never greater than [`SteamUploadRetries::attempts`].
pub fn run_steam_upload<B: SteamUploadBackend>(
    retries: SteamUploadRetries,
    backend: &mut B,
) -> Result<SteamUploadReceipt, SteamUploadRetryError> {
    let bound = retries.attempts();
    let mut attempt = 1u32;
    while attempt <= bound {
        match backend.attempt() {
            SteamUploadOutcome::Accepted => {
                backend.commit();
                return Ok(SteamUploadReceipt { attempts: attempt });
            }
            SteamUploadOutcome::Transient { detail } => {
                backend.rollback();
                if attempt == bound {
                    return Err(SteamUploadRetryError::RetryLimit {
                        attempts: attempt,
                        detail: nonempty(detail),
                    });
                }
                attempt += 1;
            }
            SteamUploadOutcome::Permanent { detail } => {
                backend.rollback();
                return Err(SteamUploadRetryError::Permanent {
                    attempts: attempt,
                    detail,
                });
            }
            SteamUploadOutcome::Cancelled => {
                backend.rollback();
                return Err(SteamUploadRetryError::Cancelled { attempts: attempt });
            }
        }
    }
    Err(SteamUploadRetryError::RetryLimit {
        attempts: bound,
        detail: "transient".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Script {
        steps: Vec<SteamUploadOutcome>,
        calls: u32,
        committed: bool,
        rollbacks: u32,
    }

    impl Script {
        fn new(steps: Vec<SteamUploadOutcome>) -> Self {
            Self {
                steps,
                calls: 0,
                committed: false,
                rollbacks: 0,
            }
        }
    }

    impl SteamUploadBackend for Script {
        fn attempt(&mut self) -> SteamUploadOutcome {
            let index = self.calls as usize;
            self.calls += 1;
            match self.steps.get(index) {
                Some(outcome) => outcome.clone(),
                None => SteamUploadOutcome::Permanent {
                    detail: "script exhausted".to_string(),
                },
            }
        }

        fn commit(&mut self) {
            self.committed = true;
        }

        fn rollback(&mut self) {
            self.rollbacks += 1;
            self.committed = false;
        }
    }

    fn bound(attempts: u32) -> SteamUploadRetries {
        SteamUploadRetries::try_new(attempts).expect("test bound")
    }

    fn transient(detail: &str) -> SteamUploadOutcome {
        SteamUploadOutcome::Transient {
            detail: detail.to_string(),
        }
    }

    fn permanent(detail: &str) -> SteamUploadOutcome {
        SteamUploadOutcome::Permanent {
            detail: detail.to_string(),
        }
    }

    #[test]
    fn kib_steam_upload_retry_accepts_on_the_first_call() {
        let mut script = Script::new(vec![SteamUploadOutcome::Accepted]);
        let receipt = run_steam_upload(bound(3), &mut script).expect("accepted");
        assert_eq!(receipt.attempts, 1);
        assert_eq!(script.calls, 1);
        assert!(script.committed);
        assert_eq!(script.rollbacks, 0);
    }

    #[test]
    fn kib_steam_upload_retry_transient_then_accepts() {
        let mut script = Script::new(vec![transient("busy"), SteamUploadOutcome::Accepted]);
        let receipt = run_steam_upload(bound(3), &mut script).expect("accepted after transient");
        assert_eq!(receipt.attempts, 2);
        assert_eq!(script.calls, 2);
        assert!(script.committed);
        assert_eq!(script.rollbacks, 1);
    }

    #[test]
    fn kib_steam_upload_retry_permanent_stops() {
        let mut script = Script::new(vec![permanent("rejected"), SteamUploadOutcome::Accepted]);
        let err = run_steam_upload(bound(4), &mut script).expect_err("permanent");
        assert_eq!(err.code(), "steam_upload_permanent");
        assert_eq!(script.calls, 1, "a later accept must not run");
        assert!(!script.committed);
        assert_eq!(script.rollbacks, 1);
        match err {
            SteamUploadRetryError::Permanent { attempts, detail } => {
                assert_eq!(attempts, 1);
                assert_eq!(detail, "rejected");
            }
            other => panic!("expected permanent, got {other:?}"),
        }
    }

    #[test]
    fn kib_steam_upload_retry_cancel_stops() {
        let mut script = Script::new(vec![SteamUploadOutcome::Cancelled, SteamUploadOutcome::Accepted]);
        let err = run_steam_upload(bound(4), &mut script).expect_err("cancelled");
        assert_eq!(err.code(), "steam_upload_cancelled");
        assert_eq!(script.calls, 1);
        assert!(!script.committed);
        assert_eq!(script.rollbacks, 1);
        assert!(matches!(err, SteamUploadRetryError::Cancelled { attempts: 1 }));
    }

    #[test]
    fn kib_steam_upload_retry_cancel_after_transient() {
        let mut script = Script::new(vec![transient("busy"), SteamUploadOutcome::Cancelled]);
        let err = run_steam_upload(bound(4), &mut script).expect_err("cancelled");
        assert_eq!(err.code(), "steam_upload_cancelled");
        assert_eq!(script.calls, 2);
        assert!(!script.committed);
        assert_eq!(script.rollbacks, 2);
    }

    #[test]
    fn kib_steam_upload_retry_limit() {
        let mut script = Script::new(vec![
            transient("one"),
            transient("two"),
            transient("three"),
            SteamUploadOutcome::Accepted,
        ]);
        let err = run_steam_upload(bound(3), &mut script).expect_err("limit");
        assert_eq!(err.code(), "steam_upload_retry_limit");
        assert_eq!(script.calls, 3, "the accept past the bound must not run");
        assert!(!script.committed);
        assert_eq!(script.rollbacks, 3);
        match err {
            SteamUploadRetryError::RetryLimit { attempts, detail } => {
                assert_eq!(attempts, 3);
                assert_eq!(detail, "three");
            }
            other => panic!("expected retry limit, got {other:?}"),
        }
    }

    #[test]
    fn kib_steam_upload_retry_invalid_bound_refuses() {
        for requested in [0, STEAM_UPLOAD_RETRY_MAX + 1] {
            let err = SteamUploadRetries::try_new(requested).expect_err("refused");
            assert_eq!(err.code(), "steam_upload_retries_invalid");
            match err {
                SteamUploadRetryError::InvalidBound { requested: got, max } => {
                    assert_eq!(got, requested);
                    assert_eq!(max, STEAM_UPLOAD_RETRY_MAX);
                }
                other => panic!("expected invalid bound, got {other:?}"),
            }
        }
        assert!(SteamUploadRetries::try_new(STEAM_UPLOAD_RETRY_MAX).is_ok());
    }

    #[test]
    fn kib_steam_upload_retry_default_is_one_attempt() {
        let mut script = Script::new(vec![transient("busy"), SteamUploadOutcome::Accepted]);
        let err = run_steam_upload(bound(SteamUploadRetries::DEFAULT_ATTEMPTS), &mut script)
            .expect_err("one attempt");
        assert_eq!(err.code(), "steam_upload_retry_limit");
        assert_eq!(script.calls, 1);
        assert_eq!(script.rollbacks, 1);
        assert!(!script.committed);
    }

    #[test]
    fn kib_steam_upload_retry_empty_transient_detail() {
        let mut script = Script::new(vec![transient("")]);
        let err = run_steam_upload(bound(1), &mut script).expect_err("limit");
        match err {
            SteamUploadRetryError::RetryLimit { attempts, detail } => {
                assert_eq!(attempts, 1);
                assert_eq!(detail, "transient");
            }
            other => panic!("expected retry limit, got {other:?}"),
        }
    }

    #[test]
    fn kib_steam_upload_retry_permanent_after_transient() {
        let mut script = Script::new(vec![transient("busy"), permanent("rejected")]);
        let err = run_steam_upload(bound(4), &mut script).expect_err("permanent");
        assert_eq!(err.code(), "steam_upload_permanent");
        assert_eq!(script.calls, 2);
        assert_eq!(script.rollbacks, 2);
        assert!(!script.committed);
    }

    #[test]
    fn kib_steam_upload_retry_classify_transient_permanent_cancel() {
        let accepted = classify_steamcmd_exit(SteamcmdExit {
            success: true,
            code: Some(0),
            signal: None,
        });
        assert_eq!(accepted, SteamUploadOutcome::Accepted);

        let permanent = classify_steamcmd_exit(SteamcmdExit {
            success: false,
            code: Some(1),
            signal: None,
        });
        assert_eq!(
            permanent,
            SteamUploadOutcome::Permanent {
                detail: "steamcmd exited 1".to_string(),
            }
        );

        let transient = classify_steamcmd_exit(SteamcmdExit {
            success: false,
            code: Some(7),
            signal: None,
        });
        assert_eq!(
            transient,
            SteamUploadOutcome::Transient {
                detail: "steamcmd exited 7".to_string(),
            }
        );

        for code in [130, 143, 0xC000_013Au32 as i32] {
            let outcome = classify_steamcmd_exit(SteamcmdExit {
                success: false,
                code: Some(code),
                signal: None,
            });
            assert_eq!(outcome, SteamUploadOutcome::Cancelled, "code {code}");
        }

        for signal in [2, 15] {
            let outcome = classify_steamcmd_exit(SteamcmdExit {
                success: false,
                code: None,
                signal: Some(signal),
            });
            assert_eq!(outcome, SteamUploadOutcome::Cancelled, "signal {signal}");
        }

        let other_signal = classify_steamcmd_exit(SteamcmdExit {
            success: false,
            code: None,
            signal: Some(9),
        });
        assert_eq!(
            other_signal,
            SteamUploadOutcome::Transient {
                detail: "steamcmd signal 9".to_string(),
            }
        );

        let no_status = classify_steamcmd_exit(SteamcmdExit {
            success: false,
            code: None,
            signal: None,
        });
        assert_eq!(
            no_status,
            SteamUploadOutcome::Transient {
                detail: "steamcmd failed without a status".to_string(),
            }
        );
    }
}
