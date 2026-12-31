// SPDX-License-Identifier: MPL-2.0
//! Process and host facts the Linux kernel publishes as text in procfs (ADR-15360,
//! `docs/04-conventions.md` § 8): the one place the crates above the seam read them from.
//!
//! Linux and Android read the file. Every other target returns [`std::io::ErrorKind::Unsupported`],
//! so a caller can tell "this system has no such file" from "the process is gone".
//! [`crate::process_memory`] and [`crate::process`] answer the memory and descriptor questions on
//! every target; prefer them to parsing a text returned here.

use std::io;

/// Host load: the 1, 5 and 15 minute averages, running and total tasks, last process id.
///
/// # Errors
/// The file cannot be read, or `Unsupported` off Linux and Android.
pub fn load_average() -> io::Result<String> {
    imp::read("loadavg")
}

/// The processor table, one block per logical processor.
///
/// # Errors
/// The file cannot be read, or `Unsupported` off Linux and Android.
pub fn cpu_info() -> io::Result<String> {
    imp::read("cpuinfo")
}

/// The host's memory counters, one `Name: value kB` line each.
///
/// # Errors
/// The file cannot be read, or `Unsupported` off Linux and Android.
pub fn memory_info() -> io::Result<String> {
    imp::read("meminfo")
}

/// Kernel counters since boot; the `btime` line is the boot time in Unix seconds.
///
/// # Errors
/// The file cannot be read, or `Unsupported` off Linux and Android.
pub fn system_stat() -> io::Result<String> {
    imp::read("stat")
}

/// The one-line `stat` record of this process.
///
/// # Errors
/// The file cannot be read, or `Unsupported` off Linux and Android.
pub fn self_stat() -> io::Result<String> {
    imp::read("self/stat")
}

/// The `Name: value` status lines of this process.
///
/// # Errors
/// The file cannot be read, or `Unsupported` off Linux and Android.
pub fn self_status() -> io::Result<String> {
    imp::read("self/status")
}

/// The one-line `stat` record of process `pid`.
///
/// # Errors
/// `NotFound` when no such process exists, `ESRCH` when it ended during the read, or `Unsupported`
/// off Linux and Android.
pub fn process_stat(pid: u32) -> io::Result<String> {
    imp::read(&format!("{pid}/stat"))
}

/// The `Name: value` status lines of process `pid`.
///
/// # Errors
/// As [`process_stat`].
pub fn process_status(pid: u32) -> io::Result<String> {
    imp::read(&format!("{pid}/status"))
}

/// Whether process `pid` still runs: `false` when it is gone, or has ended and waits for its parent
/// to reap it (state `Z` or `X`).
///
/// # Errors
/// The record exists but cannot be read, or `Unsupported` off Linux and Android.
pub fn process_runs(pid: u32) -> io::Result<bool> {
    match process_stat(pid) {
        Ok(stat) => Ok(!matches!(state_of(&stat), Some(b'Z' | b'X'))),
        Err(error) if is_gone(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether procfs lists process `pid`, ended but unreaped processes included.
///
/// # Errors
/// `NotFound` when procfs is not mounted, or `Unsupported` off Linux and Android.
pub fn process_listed(pid: u32) -> io::Result<bool> {
    imp::process_listed(pid)
}

/// The state letter of a `stat` record: the first field after the last `)`, because the command name
/// can hold a `)` itself.
fn state_of(stat: &str) -> Option<u8> {
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().next()?.bytes().next()
}

/// `ENOENT` on open, or `ESRCH` (3) when the process ended between the open and the read.
fn is_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(3)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use std::io;
    use std::path::Path;

    const ROOT: &str = "/proc";

    pub(super) fn read(name: &str) -> io::Result<String> {
        std::fs::read_to_string(Path::new(ROOT).join(name))
    }

    pub(super) fn process_listed(pid: u32) -> io::Result<bool> {
        let root = Path::new(ROOT);
        // Without the entry every process has for itself there is no procfs to ask.
        if !root.join("self").exists() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "procfs is not mounted"));
        }
        Ok(root.join(pid.to_string()).exists())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod imp {
    use std::io;

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "this system has no Linux procfs")
    }

    pub(super) fn read(_name: &str) -> io::Result<String> {
        Err(unsupported())
    }

    pub(super) fn process_listed(_pid: u32) -> io::Result<bool> {
        Err(unsupported())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process id above the kernel's `PID_MAX_LIMIT` (2^22), so none can have it.
    const NO_SUCH_PID: u32 = 1 << 30;

    #[test]
    fn the_state_letter_follows_the_last_parenthesis() {
        assert_eq!(state_of("7 (a) Z (b) S 1 7"), Some(b'S'));
        assert_eq!(state_of("7 (sleep) Z 1 7"), Some(b'Z'));
        assert_eq!(state_of("no record"), None);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn this_process_is_readable_and_an_impossible_one_is_gone() {
        let me = std::process::id();
        assert!(self_stat().expect("own stat").contains(&format!("{me} (")));
        assert!(self_status().expect("own status").contains("VmRSS:"));
        assert!(process_stat(me).is_ok() && process_status(me).is_ok());
        assert!(process_runs(me).expect("own state"));
        assert!(process_listed(me).expect("procfs"));
        assert!(!process_runs(NO_SUCH_PID).expect("a missing process is an answer"));
        assert!(!process_listed(NO_SUCH_PID).expect("procfs"));
        assert!(process_stat(NO_SUCH_PID).is_err_and(|e| is_gone(&e)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_ended_child_nobody_reaped_does_not_run_but_is_listed() {
        let mut child = std::process::Command::new("true").spawn().expect("spawn");
        let pid = child.id();
        // `wait` would reap it; `exited_unreaped` leaves the zombie in place.
        while crate::child_bind::exited_unreaped(&child) == Some(false) {
            std::thread::yield_now();
        }
        assert!(!process_runs(pid).expect("a zombie is an answer"));
        assert!(process_listed(pid).expect("procfs"));
        child.wait().expect("reap");
        assert!(!process_listed(pid).expect("procfs"));
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    #[test]
    fn a_target_without_procfs_says_unsupported() {
        let unsupported = |r: io::Result<String>| r.is_err_and(|e| e.kind() == io::ErrorKind::Unsupported);
        assert!(unsupported(load_average()) && unsupported(self_stat()) && unsupported(process_stat(1)));
        assert!(process_runs(NO_SUCH_PID).is_err_and(|e| e.kind() == io::ErrorKind::Unsupported));
        assert!(process_listed(NO_SUCH_PID).is_err_and(|e| e.kind() == io::ErrorKind::Unsupported));
    }
}
