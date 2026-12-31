// SPDX-License-Identifier: MPL-2.0
//! The open-files limit at start (ADR-16006): the soft `RLIMIT_NOFILE` is raised to
//! `min(hard, target)` on Linux, macOS and FreeBSD, and the call is a no-op elsewhere. Only one
//! test in this binary moves the limit, so no other test races it.

#![allow(
    unsafe_code,
    reason = "the Linux test reads and lowers RLIMIT_NOFILE through libc"
)]

use regia_platform::open_files::{OpenFilesOutcome, planned_soft_limit, raise_soft_limit};

#[test]
fn the_planned_soft_limit_is_min_of_hard_and_target_and_never_lowers() {
    assert_eq!(planned_soft_limit(1024, 524_288, 8192), Some(8192));
    assert_eq!(planned_soft_limit(1024, 4096, 8192), Some(4096));
    assert_eq!(planned_soft_limit(8192, 524_288, 8192), None);
    assert_eq!(planned_soft_limit(65_536, 524_288, 8192), None, "never lowered");
    assert_eq!(planned_soft_limit(1024, u64::MAX, 8192), Some(8192));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_raises_the_soft_limit_to_min_of_hard_and_target() {
    let read = || {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `getrlimit` writes the struct it is given and nothing else.
        let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) };
        assert_eq!(rc, 0, "getrlimit");
        limit
    };
    let start = read();
    let hard = start.rlim_max;
    // Lower the soft limit first so the raise has something to do whatever the shell set.
    let low = libc::rlimit {
        rlim_cur: hard.min(128),
        rlim_max: hard,
    };
    // SAFETY: `setrlimit` reads the struct it is given.
    let rc = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const low) };
    assert_eq!(rc, 0, "setrlimit (lower)");

    let target = 4096;
    let outcome = raise_soft_limit(target);
    let expected = hard.min(target);
    assert_eq!(read().rlim_cur, expected, "{outcome:?}");
    match outcome {
        OpenFilesOutcome::Raised {
            from,
            to,
            hard: reported,
        } => {
            assert_eq!(from, low.rlim_cur);
            assert_eq!(to, expected);
            assert_eq!(reported, hard);
        }
        OpenFilesOutcome::AlreadyEnough { soft, .. } => assert_eq!(soft, expected),
        other => panic!("unexpected outcome {other:?}"),
    }
    assert_eq!(read().rlim_max, hard, "the hard limit is untouched");
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
#[test]
fn windows_and_android_are_a_no_op() {
    assert_eq!(raise_soft_limit(4096), OpenFilesOutcome::Unsupported);
}
