// SPDX-License-Identifier: MPL-2.0
//! FreeBSD (ADR-15360): the exit hook, the present clock and the process start time through libc
//! and `sysctl(3)`.

use std::mem::MaybeUninit;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Not done here (`false`): the sky worker keeps the default priority. `setpriority(2)` names a
/// whole process on FreeBSD, so the Linux call would slow the frame thread as well, and the
/// per-thread idle class (`rtprio_thread(2)`) needs a privilege by default.
pub(crate) fn lower_current_thread_priority() -> bool {
    false
}

/// Reads `CLOCK_MONOTONIC` in nanoseconds: the clock `std::time::Instant` reads on FreeBSD, so a
/// driver timestamp can be placed on the `Instant` timeline (ADR-14604). `None` if the call fails.
#[allow(unsafe_code)]
pub(crate) fn monotonic_clock_ns() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime` writes only the timespec we own.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) } != 0 {
        return None;
    }
    let secs = u64::try_from(ts.tv_sec).ok()?;
    let nanos = u64::try_from(ts.tv_nsec).ok()?;
    secs.checked_mul(1_000_000_000)?.checked_add(nanos)
}

/// Time since the process was created (`ki_start` of its `kern.proc.pid` record, a wall-clock
/// time), so the boot timeline counts the dynamic loader and everything before `main`. `None` if
/// the record cannot be read or is not the layout this build was compiled for.
#[allow(unsafe_code)]
pub(crate) fn process_age() -> Option<Duration> {
    let pid = libc::pid_t::try_from(std::process::id()).ok()?;
    let mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut record = MaybeUninit::<libc::kinfo_proc>::zeroed();
    let mut len = size_of::<libc::kinfo_proc>();
    // SAFETY: `mib` holds the four integers the count promises, `record` is writable for `len`
    // bytes, and the kernel writes at most `len` bytes and stores the count back in `len`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_ptr(),
            4,
            record.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null(),
            0,
        )
    };
    if rc != 0 || len != size_of::<libc::kinfo_proc>() {
        return None;
    }
    // SAFETY: the buffer was zeroed and the kernel then filled all of it; `kinfo_proc` holds only
    // integers, byte arrays and addresses that are never dereferenced.
    let record = unsafe { record.assume_init() };
    if usize::try_from(record.ki_structsize) != Ok(size_of::<libc::kinfo_proc>()) {
        return None;
    }
    let start = Duration::new(
        u64::try_from(record.ki_start.tv_sec).ok()?,
        u32::try_from(record.ki_start.tv_usec).ok()?.checked_mul(1_000)?,
    );
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .checked_sub(start)
}

/// Runs `hook` when the process exits (`atexit`), before the exit handlers registered earlier
/// (a loaded GPU driver's). `false` if it could not be registered.
#[allow(unsafe_code)]
pub(crate) fn at_exit(hook: extern "C" fn()) -> bool {
    // SAFETY: `atexit` stores a plain function pointer; `hook` must not unwind, which every
    // caller guarantees by catching panics inside it.
    unsafe { libc::atexit(hook) == 0 }
}

/// Whether the renderer keeps its first Vulkan instance until the process ends (ADR-5794):
/// `true`. The Vulkan loader is the one Linux uses: it loads every installed driver library for
/// each new instance and unloads it with the last one, and `rtld(1)` also takes a late library's
/// static thread-local storage out of a small fixed reserve (`LD_STATIC_TLS_EXTRA`).
pub(crate) fn keeps_vulkan_drivers_loaded() -> bool {
    true
}

/// No Metal device on this platform (ADR-5860): the allocator report is the only GPU figure.
pub(crate) fn device_allocated_bytes(_device: &wgpu::Device) -> Option<u64> {
    None
}

/// Not macOS: no `SystemVersion.plist` (ADR-8896).
pub(crate) fn macos_system_version_plist() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's start time lies before now, and the age only grows.
    #[test]
    fn the_process_has_an_age() {
        let first = process_age().expect("the kernel has a record of this process");
        assert!(first > Duration::ZERO, "{first:?}");
        let clock = monotonic_clock_ns().expect("the monotonic clock reads");
        assert!(monotonic_clock_ns().is_some_and(|later| later >= clock));
    }
}
