// SPDX-License-Identifier: MPL-2.0
//! macOS thread CPU clock (`clock_gettime` with Apple's thread clock id).

/// Apple's `CLOCK_THREAD_CPUTIME_ID` (`<time.h>` value 16).
const THREAD_CLOCK: libc::clockid_t = 16;

/// Nanoseconds of CPU time this thread has consumed.
#[allow(
    unsafe_code,
    reason = "ADR-8498: clock_gettime reads this thread's CPU clock; the value is never hashed"
)]
pub fn thread_cpu_now_ns() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // det-scan: allow(wall_clock): profiling only, never hashed
    // SAFETY: `ts` is a writable timespec; the thread clock id needs no handle and
    // writes only that out-pointer.
    let rc = unsafe { libc::clock_gettime(THREAD_CLOCK, &mut ts) };
    if rc != 0 {
        return None;
    }
    let sec = u64::try_from(ts.tv_sec).ok()?;
    let nsec = u64::try_from(ts.tv_nsec).ok()?;
    Some(sec.saturating_mul(1_000_000_000).saturating_add(nsec))
}

/// The thread clock's step in nanoseconds (`clock_getres`), or `None` if the call fails.
#[allow(
    unsafe_code,
    reason = "ADR-10139: clock_getres reads the thread clock's resolution; the value is never hashed"
)]
pub fn thread_cpu_step_ns() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // det-scan: allow(wall_clock): profiling only, never hashed
    // SAFETY: `ts` is a writable timespec; the call writes only that out-pointer.
    let rc = unsafe { libc::clock_getres(THREAD_CLOCK, &mut ts) };
    if rc != 0 {
        return None;
    }
    let sec = u64::try_from(ts.tv_sec).ok()?;
    let nsec = u64::try_from(ts.tv_nsec).ok()?;
    Some(sec.saturating_mul(1_000_000_000).saturating_add(nsec))
}
