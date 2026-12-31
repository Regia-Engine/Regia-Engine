// SPDX-License-Identifier: MPL-2.0
//! The process-wide "no update checks" switch (`--no-update-check`, ADR-16006).
//!
//! A game, the editor or the CLI started with [`NO_UPDATE_CHECK_FLAG`], or with
//! [`NO_UPDATE_CHECK_ENV`] set to anything but empty or `0`, makes no network update check for that
//! run: `regia_update::Updates::start_check` asks [`disabled`] before it sends anything, which covers
//! the check on start and the agent's `update.check`. The switch lives here, below every crate that
//! could check, so a crate that parses arguments does not need the update crate to turn it on.

use std::sync::atomic::{AtomicBool, Ordering};

/// The launch flag that turns every network update check off for this run.
pub const NO_UPDATE_CHECK_FLAG: &str = "--no-update-check";

/// The environment variable that does the same as [`NO_UPDATE_CHECK_FLAG`]: any value but empty
/// or `0`. Child processes inherit it where the flag would have to be passed on.
pub const NO_UPDATE_CHECK_ENV: &str = "REGIA_NO_UPDATE_CHECK";

static DISABLED: AtomicBool = AtomicBool::new(false);

/// Turns every network update check off for the rest of this process.
pub fn disable() {
    DISABLED.store(true, Ordering::SeqCst);
}

/// Sets the switch from a launch argument list (the program name included or not): `true` when
/// [`NO_UPDATE_CHECK_FLAG`] is among them. Without the flag the switch is left as it was, so a
/// second call with other arguments never turns checks back on.
pub fn apply_launch_args(args: impl IntoIterator<Item = String>) -> bool {
    let seen = args.into_iter().any(|arg| arg == NO_UPDATE_CHECK_FLAG);
    if seen {
        disable();
    }
    seen
}

/// Whether an environment value of [`NO_UPDATE_CHECK_ENV`] turns checks off.
#[must_use]
pub fn env_value_disables(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Whether update checks are off for this process: [`disable`] or [`apply_launch_args`] ran, or
/// [`NO_UPDATE_CHECK_ENV`] says so.
#[must_use]
pub fn disabled() -> bool {
    DISABLED.load(Ordering::SeqCst)
        || env_value_disables(crate::brand::env_var_os(NO_UPDATE_CHECK_ENV).as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_values_that_turn_checks_off() {
        assert!(!env_value_disables(None));
        assert!(!env_value_disables(Some(std::ffi::OsStr::new(""))));
        assert!(!env_value_disables(Some(std::ffi::OsStr::new("0"))));
        assert!(env_value_disables(Some(std::ffi::OsStr::new("1"))));
        assert!(env_value_disables(Some(std::ffi::OsStr::new("yes"))));
    }

    #[test]
    fn arguments_without_the_flag_change_nothing() {
        assert!(!apply_launch_args(["game".to_owned(), "--windowed".to_owned()]));
    }
}
