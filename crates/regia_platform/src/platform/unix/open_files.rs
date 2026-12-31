// SPDX-License-Identifier: MPL-2.0
//! `RLIMIT_NOFILE` through `getrlimit` / `setrlimit` (`crate::open_files`, ADR-16006): Linux,
//! macOS and FreeBSD.

use crate::open_files::{OpenFilesOutcome, planned_soft_limit};

/// `target` capped where the platform needs it: macOS `setrlimit` refuses a `RLIMIT_NOFILE` soft limit
/// above `OPEN_MAX` (10240) with `EINVAL`, even when the hard limit is `RLIM_INFINITY` (setrlimit(2)
/// COMPATIBILITY).
#[cfg(target_os = "macos")]
fn platform_cap(target: u64) -> u64 {
    target.min(10240)
}

/// `target` unchanged: Linux and FreeBSD take any soft limit up to the hard one.
#[cfg(not(target_os = "macos"))]
fn platform_cap(target: u64) -> u64 {
    target
}

#[allow(
    clippy::useless_conversion,
    reason = "rlim_t is u64 on Linux and macOS, i64 on FreeBSD"
)]
fn as_u64(value: libc::rlim_t) -> u64 {
    if value == libc::RLIM_INFINITY {
        u64::MAX
    } else {
        u64::try_from(value).unwrap_or(u64::MAX)
    }
}

/// `value` as an `rlim_t`, or `ceiling` where it does not fit. The planned limit never exceeds the
/// hard limit, so only an infinite hard limit (FreeBSD's `rlim_t` is `i64`) can take the fallback.
#[allow(
    clippy::unnecessary_fallible_conversions,
    reason = "rlim_t is u64 on Linux and macOS, i64 on FreeBSD"
)]
fn as_rlim(value: u64, ceiling: libc::rlim_t) -> libc::rlim_t {
    libc::rlim_t::try_from(value).unwrap_or(ceiling)
}

/// Raises the soft open-files limit to `min(hard, target)`; never lowers it.
pub(crate) fn raise_open_files_limit(target: u64) -> OpenFilesOutcome {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` writes only the struct it is given, which lives for the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return OpenFilesOutcome::Failed {
            soft: 0,
            hard: 0,
            error: std::io::Error::last_os_error().to_string(),
        };
    }
    let soft = as_u64(limit.rlim_cur);
    let hard = as_u64(limit.rlim_max);
    let Some(to) = planned_soft_limit(soft, hard, platform_cap(target)) else {
        return OpenFilesOutcome::AlreadyEnough { soft, hard };
    };
    let raised = libc::rlimit {
        rlim_cur: as_rlim(to, limit.rlim_max),
        rlim_max: limit.rlim_max,
    };
    // SAFETY: `setrlimit` only reads the struct it is given, which lives for the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const raised) } != 0 {
        return OpenFilesOutcome::Failed {
            soft,
            hard,
            error: std::io::Error::last_os_error().to_string(),
        };
    }
    OpenFilesOutcome::Raised { from: soft, to, hard }
}
