// SPDX-License-Identifier: MPL-2.0
//! Consumer of [`regia_steam::depot_upload`] for `regia steam upload`.
//!
//! The CLI flag `--retries` is the attempt count passed here. This module does
//! not read `STEAM_USERNAME`, `STEAM_PASSWORD` or `STEAM_TOTP`.

use regia_steam::depot_upload::{
    SteamUploadBackend, SteamUploadReceipt, SteamUploadRetries, SteamUploadRetryError, run_steam_upload,
};

/// Applies `retries` (the `--retries` flag) and runs `backend`.
///
/// `retries` is the total number of attempts, including the first. An out-of-range
/// value is refused before `backend` is called.
pub fn run_depot_upload<B: SteamUploadBackend>(
    retries: u32,
    backend: &mut B,
) -> Result<SteamUploadReceipt, SteamUploadRetryError> {
    let bound = SteamUploadRetries::try_new(retries)?;
    run_steam_upload(bound, backend)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_steam::depot_upload::SteamUploadOutcome;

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

    /// The flag value is the producer's attempt bound. No Steam credentials are read.
    #[test]
    fn kib_steam_upload_retry_flag_is_the_attempt_bound() {
        let mut script = Script::new(vec![
            transient("one"),
            transient("two"),
            SteamUploadOutcome::Accepted,
        ]);
        let receipt = run_depot_upload(3, &mut script).expect("flag 3 accepts on the third call");
        assert_eq!(receipt.attempts, 3);
        assert_eq!(script.calls, 3);
        assert!(script.committed);
        assert_eq!(script.rollbacks, 2);
    }

    #[test]
    fn kib_steam_upload_retry_transient_then_accepts() {
        let mut script = Script::new(vec![transient("busy"), SteamUploadOutcome::Accepted]);
        let receipt = run_depot_upload(4, &mut script).expect("accepted after transient");
        assert_eq!(receipt.attempts, 2);
        assert!(script.committed);
        assert_eq!(script.rollbacks, 1);
        assert_eq!(script.calls, 2);
    }

    #[test]
    fn kib_steam_upload_retry_permanent_stops() {
        let mut script = Script::new(vec![permanent("rejected"), SteamUploadOutcome::Accepted]);
        let err = run_depot_upload(5, &mut script).expect_err("permanent");
        assert_eq!(err.code(), "steam_upload_permanent");
        assert_eq!(script.calls, 1);
        assert!(!script.committed);
        assert_eq!(script.rollbacks, 1);
    }

    #[test]
    fn kib_steam_upload_retry_cancel_stops() {
        let mut script = Script::new(vec![SteamUploadOutcome::Cancelled, SteamUploadOutcome::Accepted]);
        let err = run_depot_upload(5, &mut script).expect_err("cancelled");
        assert_eq!(err.code(), "steam_upload_cancelled");
        assert_eq!(script.calls, 1);
        assert!(!script.committed);
        assert_eq!(script.rollbacks, 1);
    }

    #[test]
    fn kib_steam_upload_retry_limit() {
        let mut script = Script::new(vec![transient("one"), transient("two"), transient("three")]);
        let err = run_depot_upload(3, &mut script).expect_err("limit");
        assert_eq!(err.code(), "steam_upload_retry_limit");
        assert_eq!(script.calls, 3);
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
    fn kib_steam_upload_retry_one_is_a_single_attempt() {
        let mut script = Script::new(vec![transient("busy"), SteamUploadOutcome::Accepted]);
        let err = run_depot_upload(1, &mut script).expect_err("one attempt");
        assert_eq!(err.code(), "steam_upload_retry_limit");
        assert_eq!(script.calls, 1);
        assert!(!script.committed);
        assert_eq!(script.rollbacks, 1);
    }

    #[test]
    fn kib_steam_upload_retry_invalid_bound_refuses() {
        let mut script = Script::new(vec![SteamUploadOutcome::Accepted]);
        for requested in [0, 9] {
            let err = run_depot_upload(requested, &mut script).expect_err("refused");
            assert_eq!(err.code(), "steam_upload_retries_invalid");
        }
        assert_eq!(script.calls, 0, "a refused bound must not call the backend");
        assert!(!script.committed);
        assert_eq!(script.rollbacks, 0);
    }
}
