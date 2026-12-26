// SPDX-License-Identifier: MPL-2.0
//! FreeBSD services (ADR-15360): what the desktop module shared with Linux (`linux.rs`) reads from
//! procfs or sysfs, or asks of a Linux-only call, done here through `sysctl(3)`, `procctl(2)`,
//! `kenv(2)` and POSIX.
//!
//! Process records come from the `kern.proc` sysctl tree as `struct kinfo_proc`. The kernel stamps
//! each record with its own structure size (`ki_structsize`); a record whose size is not the
//! layout this build was compiled for is refused instead of being read at the wrong offsets.

use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use super::linux::device_model;
use crate::process_memory::ProcessMemory;
use crate::services::OsInfo;
use crate::services::parse::os_release_value;
use crate::sleep::ClockReading;

/// Length of every `kern.proc` name used here: `CTL_KERN`, `KERN_PROC`, a selector and its argument.
const PROC_MIB_LEN: libc::c_uint = 4;

/// How often a process-group read is retried when the group grew past the buffer between the size
/// query and the read.
const GROUP_READ_ATTEMPTS: usize = 4;

/// Spare records added to the kernel's size estimate for a process-group read.
const GROUP_READ_SLACK: usize = 16;

/// The kernel's record of process `pid` (`kern.proc.pid.<pid>`): `None` when the process is gone,
/// the query fails, or the record is not the layout this build was compiled for.
fn kinfo_proc(pid: libc::pid_t) -> Option<libc::kinfo_proc> {
    let mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut record = MaybeUninit::<libc::kinfo_proc>::zeroed();
    let mut len = size_of::<libc::kinfo_proc>();
    // SAFETY: `mib` holds the four integers `PROC_MIB_LEN` promises, `record` is writable for
    // `len` bytes, and the kernel writes at most `len` bytes and stores the count back in `len`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_ptr(),
            PROC_MIB_LEN,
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
    // integers, byte arrays and addresses that are never dereferenced, so every bit pattern is a
    // valid value.
    let record = unsafe { record.assume_init() };
    (usize::try_from(record.ki_structsize) == Ok(size_of::<libc::kinfo_proc>())).then_some(record)
}

/// This process's id as the kernel's `pid_t`.
fn own_pid() -> libc::pid_t {
    // SAFETY: `getpid` takes no arguments and cannot fail.
    unsafe { libc::getpid() }
}

/// Resident memory from this process's `kinfo_proc` record (`ki_rssize`, in pages) and the peak
/// from `getrusage(2)` (`ru_maxrss`, in kilobytes).
///
/// The kernel raises `ru_maxrss` on its statistics clock, so it can trail the resident size read a
/// moment later; the peak reported is never below the resident size.
pub(crate) fn process_memory() -> Option<ProcessMemory> {
    let record = kinfo_proc(own_pid())?;
    // SAFETY: `sysconf` takes an integer name and returns a number.
    let page_bytes = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    let resident_bytes = u64::try_from(record.ki_rssize).ok()?.checked_mul(page_bytes)?;
    let mut usage = MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` is a writable `rusage`, which `getrusage` fills on success.
    let read = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } == 0;
    // SAFETY: the buffer was zeroed, so it is initialised whether or not the call filled it;
    // `rusage` holds only integers.
    let usage = unsafe { usage.assume_init() };
    let peak_kib = if read {
        u64::try_from(usage.ru_maxrss).unwrap_or(0)
    } else {
        0
    };
    Some(ProcessMemory {
        resident_bytes,
        peak_resident_bytes: peak_kib.saturating_mul(1024).max(resident_bytes),
    })
}

/// Has the kernel kill the child with `SIGKILL` when its parent process exits (`procctl(2)`
/// `PROC_PDEATHSIG_CTL`), then checks that the parent is still the spawner.
///
/// The request is made in the child between `fork` and `exec`: the kernel keeps it across `exec`
/// and clears it for the child's own children. FreeBSD delivers the signal when the parent
/// *process* exits, where Linux's `PR_SET_PDEATHSIG` fires when the spawning *thread* exits.
pub(crate) fn bind_to_parent(cmd: &mut Command) {
    let parent = std::process::id();
    // SAFETY: the closure runs in the child between fork and exec. It calls only `procctl` and
    // `getppid` (plain system calls, async-signal-safe), allocates nothing and takes no lock; the
    // errors it builds from raw OS codes do not allocate either. `P_PID` with id 0 names the
    // calling process, and `signal` is the live `int` that `PROC_PDEATHSIG_CTL` reads.
    unsafe {
        cmd.pre_exec(move || {
            let mut signal: libc::c_int = libc::SIGKILL;
            if libc::procctl(libc::P_PID, 0, libc::PROC_PDEATHSIG_CTL, (&raw mut signal).cast()) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent died before `procctl`: the child was already re-parented, so no signal
            // would ever come. Refuse to start instead of running unbound.
            if u32::try_from(libc::getppid()).ok() != Some(parent) {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

/// Whether process group `group` still has a member that is not a zombie
/// (`kern.proc.pgrp.<pgid>`). An unreadable process table reports no members, as the Linux
/// `/proc` scan does; a group that outgrows the buffer on every attempt reports members.
pub(crate) fn process_group_has_live_members(group: libc::pid_t) -> bool {
    let mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PGRP, group];
    let record_bytes = size_of::<libc::kinfo_proc>();
    for _ in 0..GROUP_READ_ATTEMPTS {
        let mut needed = 0_usize;
        // SAFETY: `mib` holds the four integers `PROC_MIB_LEN` promises; a null buffer asks only
        // for the size, which the kernel stores in `needed`.
        let rc = unsafe {
            libc::sysctl(
                mib.as_ptr(),
                PROC_MIB_LEN,
                std::ptr::null_mut(),
                &raw mut needed,
                std::ptr::null(),
                0,
            )
        };
        if rc != 0 {
            return false;
        }
        let capacity = needed / record_bytes + GROUP_READ_SLACK;
        let mut members = Vec::<libc::kinfo_proc>::with_capacity(capacity);
        let mut len = capacity * record_bytes;
        // SAFETY: `members` owns `capacity` records of writable memory and `len` is that size in
        // bytes; the kernel writes at most `len` bytes and stores the count back in `len`.
        let rc = unsafe {
            libc::sysctl(
                mib.as_ptr(),
                PROC_MIB_LEN,
                members.as_mut_ptr().cast(),
                &raw mut len,
                std::ptr::null(),
                0,
            )
        };
        if rc != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return false;
        }
        let filled = (len / record_bytes).min(capacity);
        // SAFETY: the kernel wrote `len` bytes, so the first `filled` records are initialised, and
        // `filled` is within the capacity; every bit pattern is a valid `kinfo_proc`.
        unsafe { members.set_len(filled) };
        let Some(first) = members.first() else {
            return false;
        };
        if usize::try_from(first.ki_structsize) != Ok(record_bytes) {
            return false;
        }
        return members.iter().any(|member| member.ki_stat != libc::SZOMB);
    }
    true
}

/// Whether `pid` has exited and waits to be reaped.
#[cfg(test)]
pub(crate) fn is_zombie(pid: u32) -> bool {
    libc::pid_t::try_from(pid)
        .ok()
        .and_then(kinfo_proc)
        .is_some_and(|record| record.ki_stat == libc::SZOMB)
}

/// One clock as a `Duration` since its epoch.
fn clock(id: libc::clockid_t) -> Option<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a live, writable `timespec`; `clock_gettime` only writes it.
    if unsafe { libc::clock_gettime(id, &raw mut ts) } != 0 {
        return None;
    }
    Some(Duration::new(
        u64::try_from(ts.tv_sec).ok()?,
        u32::try_from(ts.tv_nsec).ok()?,
    ))
}

/// The two clocks the sleep detector compares (`crate::sleep`).
///
/// FreeBSD has no monotonic clock that counts through a suspend: its `CLOCK_BOOTTIME` is
/// `CLOCK_UPTIME`, and both stop while the machine sleeps. The wall clock does not: on resume the
/// kernel steps it forward from the hardware clock. So `awake` is `CLOCK_UPTIME` and `boot` is
/// `CLOCK_REALTIME`. A forward step of the wall clock by an administrator or a time daemon is
/// read as a sleep of that length; a backward step is read as none.
pub(crate) fn read_sleep_clocks() -> Option<ClockReading> {
    Some(ClockReading {
        awake: clock(libc::CLOCK_UPTIME)?,
        boot: clock(libc::CLOCK_REALTIME)?,
    })
}

/// The text of a sysctl's value up to its first NUL, trimmed; `None` when empty or not UTF-8.
fn text_before_nul(bytes: &[u8]) -> Option<String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let text = std::str::from_utf8(bytes.get(..end)?).ok()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A string sysctl by name.
fn sysctl_string(name: &CStr) -> Option<String> {
    let mut buf = [0_u8; 256];
    let mut len = buf.len();
    // SAFETY: `name` is NUL-terminated, `buf` is writable for `len` bytes, and the kernel writes
    // at most `len` bytes and stores the count back in `len`.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    text_before_nul(buf.get(..len)?)
}

/// A 64-bit integer sysctl by name; `None` when the kernel's value has another width.
fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut value = 0_u64;
    let mut len = size_of::<u64>();
    // SAFETY: `name` is NUL-terminated, `value` is writable for `len` bytes, and the kernel
    // stores the count it wrote back in `len`.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &raw mut len,
            std::ptr::null(),
            0,
        )
    };
    (rc == 0 && len == size_of::<u64>()).then_some(value)
}

/// A kernel environment variable (`kenv(2)`), where the boot loader leaves the SMBIOS strings.
fn kernel_env(name: &CStr) -> Option<String> {
    // The kernel caps a value at 128 bytes plus its NUL.
    const VALUE_BYTES: libc::c_int = 129;
    let mut buf = [0_u8; VALUE_BYTES as usize];
    // SAFETY: `name` is NUL-terminated and `buf` is writable for the `VALUE_BYTES` passed as its
    // length; `KENV_GET` writes at most that many bytes.
    let written = unsafe {
        libc::kenv(
            libc::KENV_GET,
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            VALUE_BYTES,
        )
    };
    if written < 0 {
        return None;
    }
    text_before_nul(&buf)
}

/// `/etc/os-release`, the `kern.osrelease`, `hw.physmem` and `hw.model` sysctls, and the SMBIOS maker
/// and product names from the kernel environment.
pub(crate) fn os_info() -> OsInfo {
    let mut info = OsInfo::unknown();
    let os_release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let distro = os_release_value(&os_release, "PRETTY_NAME")
        .or_else(|| os_release_value(&os_release, "NAME"))
        .unwrap_or_else(|| "FreeBSD".to_owned());
    info.version = match sysctl_string(c"kern.osrelease") {
        Some(kernel) => format!("{distro} (kernel {kernel})"),
        None => distro,
    };
    info.device_model = device_model(
        kernel_env(c"smbios.system.maker"),
        kernel_env(c"smbios.system.product"),
    );
    info.total_ram_bytes = sysctl_u64(c"hw.physmem").unwrap_or(0);
    info.cpu_model = sysctl_string(c"hw.model").unwrap_or_default();
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_has_a_record_and_is_not_a_zombie() {
        assert!(kinfo_proc(own_pid()).is_some());
        assert!(!is_zombie(std::process::id()));
    }

    #[test]
    fn this_process_group_has_a_live_member() {
        // SAFETY: `getpgrp` takes no arguments and cannot fail.
        let group = unsafe { libc::getpgrp() };
        assert!(process_group_has_live_members(group));
    }

    #[test]
    fn resident_memory_is_reported_and_the_peak_is_not_below_it() {
        let memory = process_memory().expect("FreeBSD reports resident memory");
        assert!(memory.resident_bytes > 0);
        assert!(memory.peak_resident_bytes >= memory.resident_bytes);
    }

    #[test]
    fn both_sleep_clocks_read() {
        assert!(read_sleep_clocks().is_some());
    }

    #[test]
    fn os_info_names_the_kernel_and_the_memory() {
        let info = os_info();
        assert!(info.version.contains("kernel"), "{}", info.version);
        assert!(info.total_ram_bytes > 0);
    }

    #[test]
    fn text_stops_at_the_first_nul() {
        assert_eq!(
            text_before_nul(b"14.4-RELEASE\0junk").as_deref(),
            Some("14.4-RELEASE")
        );
        assert_eq!(text_before_nul(b" padded \0").as_deref(), Some("padded"));
        assert_eq!(text_before_nul(b"\0"), None);
        assert_eq!(text_before_nul(&[0xff, 0xfe, 0]), None);
    }
}
