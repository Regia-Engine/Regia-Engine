// SPDX-License-Identifier: MPL-2.0
//! Crash exit codes of the dedicated server (spec 76 § 5, ADR-2440): whatever crashed, a server
//! ends with code 70, so a supervisor tells a crash from a configuration (2), port (3) or content
//! (4) failure and restarts it.
//!
//! A panic reaches 70 through the panic hook `regia::server` installs. A native fault (SIGSEGV,
//! SIGBUS, SIGILL, SIGFPE, SIGABRT, SIGTRAP: a crash in C code or a driver, a stack overflow)
//! would otherwise end the process by the signal, which a shell reports as `128 + signal`.
//! [`install_native_crash_exit`] attaches the platform's native crash handler
//! (`regia_platform::native_crash`) with a callback that ends the process with code 70 at once:
//! `_exit` on Linux (async-signal-safe: no allocation, no lock, no exit handlers) and
//! `TerminateProcess` on Windows (the deliberate-exit path the platform backend already uses).
//! The per-OS code is in `server_host/platform/` (`docs/04-conventions.md` § 8).
//!
//! Before a panic ends the process, [`install_panic_exit`] writes a short crash record
//! (`server-crash-<unix ms>.txt` in the server's log directory, and one `server crash:` line on
//! stderr, which a service manager's journal keeps): the build id, the uptime, the live
//! connections and the last tick. The host stores those vitals in process-wide atomics as it runs
//! ([`record_host_started`], [`record_tick`], [`record_live_connections`]), so the record needs no
//! lock and no access to the host, whose state a panic may have left half-updated. One server host
//! per process: a second host overwrites the first one's vitals.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use super::ExitCode;

/// File-name prefix of a server crash record in the log directory.
pub const CRASH_RECORD_PREFIX: &str = "server-crash-";

/// Unix milliseconds when the host started; 0 before a host started.
static STARTED_UNIX_MS: AtomicU64 = AtomicU64::new(0);
/// The host's last completed tick.
static LAST_TICK: AtomicU64 = AtomicU64::new(0);
/// Players on the host's ports at the last health publish (at most a second old).
static LIVE_CONNECTIONS: AtomicU32 = AtomicU32::new(0);

/// The host's vitals as a crash record reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrashVitals {
    /// Seconds since the host started (0 when no host started).
    pub uptime_s: u64,
    /// Players on the host's ports, at most a second old.
    pub live_connections: u32,
    /// The last completed tick.
    pub last_tick: u64,
    /// True once a host in this process started.
    pub host_started: bool,
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Records that a host started now: resets the tick and connection vitals.
pub fn record_host_started() {
    STARTED_UNIX_MS.store(unix_ms_now().max(1), Ordering::Relaxed);
    LAST_TICK.store(0, Ordering::Relaxed);
    LIVE_CONNECTIONS.store(0, Ordering::Relaxed);
}

/// Records the host's last completed tick (one relaxed store; called every tick).
pub fn record_tick(tick: u64) {
    LAST_TICK.store(tick, Ordering::Relaxed);
}

/// Records the players on the host's ports.
pub fn record_live_connections(players: u32) {
    LIVE_CONNECTIONS.store(players, Ordering::Relaxed);
}

/// The vitals the host last recorded.
pub fn crash_vitals() -> CrashVitals {
    let started = STARTED_UNIX_MS.load(Ordering::Relaxed);
    CrashVitals {
        uptime_s: if started == 0 {
            0
        } else {
            unix_ms_now().saturating_sub(started) / 1000
        },
        live_connections: LIVE_CONNECTIONS.load(Ordering::Relaxed),
        last_tick: LAST_TICK.load(Ordering::Relaxed),
        host_started: started != 0,
    }
}

/// The one-line crash record: `server crash: build=<id> uptime_s=<n> live_connections=<n>
/// last_tick=<n> at=<file:line>`. `location` is where the panic happened (no message: a panic
/// message may carry player data).
pub fn crash_record_line(build_id: &str, vitals: CrashVitals, location: &str) -> String {
    format!(
        "server crash: build={build_id} uptime_s={} live_connections={} last_tick={} host_started={} at={location} exit={}",
        vitals.uptime_s,
        vitals.live_connections,
        vitals.last_tick,
        vitals.host_started,
        ExitCode::Crash.code()
    )
}

/// Writes `line` to `<log_dir>/server-crash-<unix ms>.txt`. Best-effort: `None` when the directory
/// cannot be written.
pub fn write_crash_record(log_dir: &Path, line: &str) -> Option<PathBuf> {
    std::fs::create_dir_all(log_dir).ok()?;
    let path = log_dir.join(format!("{CRASH_RECORD_PREFIX}{}.txt", unix_ms_now()));
    std::fs::write(&path, format!("{line}\n")).ok()?;
    Some(path)
}

/// Installs a panic hook that writes the crash record ([`write_crash_record`] in `log_dir`, and
/// the line on stderr), runs the hook installed before it, then ends the process with
/// [`ExitCode::Crash`] (70), so a supervisor restarts the server. It ends the process before the
/// unwind or the `panic = "abort"` abort, so a shipping build exits 70 too. `build_id` names the
/// build in the record (version, commit, profile); it runs inside the hook, so it reads a build
/// identity the game registered after this call, and it must not panic or lock.
pub fn install_panic_exit(log_dir: PathBuf, build_id: fn() -> String) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info.location().map_or_else(
            || "<unknown>".to_owned(),
            |l| format!("{}:{}", l.file(), l.line()),
        );
        let line = crash_record_line(&build_id(), crash_vitals(), &location);
        let _ = write_crash_record(&log_dir, &line);
        // `eprintln!` panics on a closed stderr, which would abort inside this hook.
        let _ = writeln!(std::io::stderr(), "{line}");
        previous(info);
        std::process::exit(crash_exit_code(CrashCause::Panic).code());
    }));
}

/// What ended a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashCause {
    /// A Rust panic.
    Panic,
    /// A native fault signal (Unix signal number).
    NativeSignal(i32),
    /// A Windows structured exception (its code).
    WindowsException(u32),
}

/// The exit code of a crash: always [`ExitCode::Crash`] (70), whatever the cause, so supervisors
/// match one number.
pub fn crash_exit_code(cause: CrashCause) -> ExitCode {
    match cause {
        CrashCause::Panic | CrashCause::NativeSignal(_) | CrashCause::WindowsException(_) => ExitCode::Crash,
    }
}

/// Attaches the native crash handler that ends the process with code 70 (Linux and Windows).
/// Call it once, early in a server process; an app that already attached a handler (the feedback
/// crash monitor) keeps its own, and this returns `Err`.
///
/// # Errors
///
/// A handler is already attached, it could not be installed, or this target has none (macOS and
/// Android dedicated or listen processes keep the panic-only behaviour for now).
pub fn install_native_crash_exit() -> Result<(), String> {
    super::platform::install_native_crash_exit()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_crash_maps_to_exit_70() {
        // SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT, SIGTRAP on Linux; an access violation and a
        // stack overflow on Windows.
        let causes = [
            CrashCause::Panic,
            CrashCause::NativeSignal(11),
            CrashCause::NativeSignal(7),
            CrashCause::NativeSignal(4),
            CrashCause::NativeSignal(8),
            CrashCause::NativeSignal(6),
            CrashCause::NativeSignal(5),
            CrashCause::WindowsException(0xC000_0005),
            CrashCause::WindowsException(0xC000_00FD),
        ];
        for cause in causes {
            assert_eq!(crash_exit_code(cause), ExitCode::Crash, "{cause:?}");
            assert_eq!(crash_exit_code(cause).code(), 70, "{cause:?}");
        }
        // Distinct from every other documented code.
        for other in [ExitCode::Ok, ExitCode::Config, ExitCode::Bind, ExitCode::Content] {
            assert_ne!(other.code(), 70);
        }
    }

    /// The child side of `a_native_fault_exits_70`: only runs with the variable set.
    #[cfg(any(target_os = "linux", windows))]
    const CHILD_ENV: &str = "REGIA_TEST_NATIVE_CRASH_CHILD";

    // Ignored: on its own it has nothing to check, and a plain run would count it as a pass.
    // `a_native_fault_exits_70` runs it with `--ignored`.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    #[ignore = "the child process of a_native_fault_exits_70, which runs it"]
    fn native_crash_child() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        install_native_crash_exit().expect("attach");
        #[cfg(target_os = "linux")]
        {
            let _ = signal_hook::low_level::raise(signal_hook::consts::SIGSEGV);
        }
        #[cfg(windows)]
        {
            // An access violation in native code: the exception filter must end the process
            // with 70, not with 0xC0000005. A null `write` may be caught by the debug
            // UB-precondition panic instead of faulting, so fault through an invalid address
            // like `xtask/tests/native_crash.rs` does.
            #[allow(unsafe_code)]
            // SAFETY: writes to the invalid address 0x10, which faults at once; that is the
            // point of this child process (the attached handler must end it before this
            // returns).
            unsafe {
                std::ptr::write_volatile(std::ptr::without_provenance_mut::<u8>(0x10), 1);
            }
        }
        // Not reached: the handler ends the process with 70.
        std::process::exit(1);
    }

    /// A SIGSEGV in a process with the handler ends it with exit code 70 (not by the signal).
    /// Runs this test binary again as the child; no clock, no port.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_native_fault_exits_70() {
        use std::os::unix::process::ExitStatusExt;
        let exe = std::env::current_exe().expect("test binary");
        let status = std::process::Command::new(exe)
            .args([
                "server_host::crash::tests::native_crash_child",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("child runs");
        assert_eq!(status.signal(), None, "ended by a signal: {status:?}");
        assert_eq!(status.code(), Some(70), "{status:?}");
    }

    /// The Windows twin: an access violation in a process with the handler ends it with exit
    /// code 70 (not the NTSTATUS). Runs this test binary again as the child; no clock, no port.
    #[cfg(windows)]
    #[test]
    fn a_native_fault_exits_70() {
        let exe = std::env::current_exe().expect("test binary");
        let status = std::process::Command::new(exe)
            .args([
                "server_host::crash::tests::native_crash_child",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("child runs");
        assert_eq!(status.code(), Some(70), "{status:?}");
    }
}
