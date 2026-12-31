// SPDX-License-Identifier: MPL-2.0
//! Warn when a second process advertises over a live `endpoint.json` (spec 41 § 14.5).
//!
//! The new process still replaces the file. The warning names both pids and `REGIA_AGENT_DIR`,
//! and [`attach_hello`] adds `endpoint_conflict: { pid, started_unix_ms }` to `agent.hello` only after
//! this process observed a live other pid at startup, or found the local transport's socket held.
//! A set `REGIA_AGENT_DIR` is not a collision:
//! each process then has its own agent directory.

use std::ffi::OsString;
use std::path::Path;

use regia_app::prelude::{Resource, World};
// Derive macros emit `bevy_ecs::...` paths; the prelude re-exports the crate under that name.
use regia_ecs::prelude::bevy_ecs;
use serde_json::{Value, json};

/// The other live process that owned `endpoint.json` or the local socket when this process started.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct EndpointConflict {
    /// The owner's process id.
    pub pid: u32,
    /// When the owner started, in milliseconds since the Unix epoch: with the pid it tells the owner
    /// from a later process that got the same number. `None` when the system does not say.
    pub started_unix_ms: Option<u64>,
}

impl EndpointConflict {
    /// The owner `pid`, whose endpoint file is in `dir`.
    #[doc(hidden)]
    pub fn of(pid: u32, dir: &Path) -> Self {
        Self {
            pid,
            started_unix_ms: process_started_unix_ms(pid).or_else(|| endpoint_written_unix_ms(dir, pid)),
        }
    }
}

impl std::fmt::Display for EndpointConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid {}", self.pid)?;
        match self.started_unix_ms {
            Some(ms) => write!(f, " (started_unix_ms {ms})"),
            None => Ok(()),
        }
    }
}

/// The payload of the [`std::io::ErrorKind::AddrInUse`] error when another listener serves the local
/// transport's socket.
#[derive(Debug)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")),
    allow(dead_code)
)]
#[doc(hidden)]
pub struct SocketHeld {
    pub path: std::path::PathBuf,
    /// The listener, when the system names it.
    pub owner: Option<EndpointConflict>,
}

impl std::fmt::Display for SocketHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: another listener serves this socket", self.path.display())?;
        match &self.owner {
            Some(owner) => write!(f, ": {owner}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for SocketHeld {}

/// The owner a failed local-transport start names, unless it is this process.
#[doc(hidden)]
pub fn socket_owner(err: &std::io::Error) -> Option<EndpointConflict> {
    err.get_ref()?
        .downcast_ref::<SocketHeld>()?
        .owner
        .filter(|owner| owner.pid != std::process::id())
}

/// Reads a pid from `endpoint.json` and returns it when that process is still alive.
///
/// `agent_dir_override` is `REGIA_AGENT_DIR`. A non-empty override returns [`None`] before
/// any liveness check, so a harness that gave this process its own directory does not warn.
pub(crate) fn conflicting_pid(dir: &Path, agent_dir_override: Option<OsString>) -> Option<u32> {
    if agent_dir_override.as_ref().is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let pid = read_endpoint_pid(dir)?;
    other_pid_live(pid).then_some(pid)
}

/// Logs the collision and returns the other process, or [`None`] when there is nothing to report.
#[doc(hidden)]
pub fn observe(dir: &Path) -> Option<EndpointConflict> {
    let pid = conflicting_pid(dir, regia_core::brand::env_var_os("REGIA_AGENT_DIR"))?;
    let owner = EndpointConflict::of(pid, dir);
    tracing::warn!(target: "regia_agent", "{}", warning_line(&owner, std::process::id()));
    Some(owner)
}

/// The warning text: both pids and the variable that gives each process its own directory.
pub(crate) fn warning_line(other: &EndpointConflict, this: u32) -> String {
    format!(
        "agent endpoint collision: endpoint.json names live {other}; this process is pid {this}; \
         set REGIA_AGENT_DIR so each process has its own agent directory"
    )
}

/// Adds `endpoint_conflict` when startup observed one. The key stays absent otherwise.
#[doc(hidden)]
pub fn attach_hello(value: &mut Value, world: &World) {
    let Some(conflict) = world.get_resource::<EndpointConflict>() else {
        return;
    };
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let mut owner = json!({ "pid": conflict.pid });
    if let Some(ms) = conflict.started_unix_ms {
        owner["started_unix_ms"] = json!(ms);
    }
    object.insert("endpoint_conflict".to_owned(), owner);
}

/// When `pid` started, from procfs: `starttime` (field 22 of `stat`, clock ticks since boot) plus the
/// boot time. Linux reports both in units of 1/100 s to user space on every architecture.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn process_started_unix_ms(pid: u32) -> Option<u64> {
    let stat = regia_platform::procfs::process_stat(pid).ok()?;
    let system = regia_platform::procfs::system_stat().ok()?;
    started_from_proc(&stat, &system)
}

/// No `/proc`: the caller falls back to the endpoint file's time.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn process_started_unix_ms(_pid: u32) -> Option<u64> {
    None
}

/// The arithmetic of [`process_started_unix_ms`] on the two files' text.
#[cfg(any(target_os = "linux", target_os = "android", test))]
fn started_from_proc(stat: &str, system: &str) -> Option<u64> {
    // Field 3 is the first one after the last `)` (the comm can contain `)`).
    let ticks: u64 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    let boot_secs: u64 = system
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    boot_secs.checked_mul(1000)?.checked_add(ticks.checked_mul(10)?)
}

/// When `endpoint.json` was written, if it names `pid`: a process writes it as its agent server starts.
fn endpoint_written_unix_ms(dir: &Path, pid: u32) -> Option<u64> {
    if read_endpoint_pid(dir) != Some(pid) {
        return None;
    }
    let written = std::fs::metadata(dir.join("endpoint.json"))
        .ok()?
        .modified()
        .ok()?;
    let since = written.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

/// Pid field only. A missing file, a link, or a file without `pid` is not a collision.
fn read_endpoint_pid(dir: &Path) -> Option<u32> {
    let bytes = regia_core::project_path::read_regular_capped(&dir.join("endpoint.json"), 64 * 1024).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    u32::try_from(value.get("pid")?.as_u64()?).ok()
}

/// Another pid that can still run. This process, pid 0, a dead pid, and a zombie are not.
fn other_pid_live(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    #[cfg(windows)]
    {
        regia_platform::native_crash::process_alive(pid)
    }
    #[cfg(unix)]
    {
        // `kill(pid, 0)` succeeds for a zombie. A state of `Z` or `X` is not a live process.
        posix_alive::signal_zero(pid) && unix_not_zombie(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// True when `pid` is not a zombie. A target without procfs trusts `kill(pid, 0)`; a record that
/// cannot be read on one that has it does not count as a live process.
#[cfg(unix)]
fn unix_not_zombie(pid: u32) -> bool {
    match regia_platform::procfs::process_runs(pid) {
        Ok(runs) => runs,
        Err(error) => error.kind() == std::io::ErrorKind::Unsupported,
    }
}

/// POSIX `kill(pid, 0)`: existence, no signal. `EPERM` means the pid is alive under another user.
#[cfg(unix)]
mod posix_alive {
    #![allow(unsafe_code)] // `kill` with signal 0 has no wrapper in std.

    // SAFETY: the POSIX signature of `kill(2)`; `pid_t` and `int` are 32-bit on every Unix target.
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub(super) fn signal_zero(pid: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: signal 0 does not deliver a signal. It only reports whether `pid` exists.
        let rc = unsafe { kill(pid, 0) };
        rc == 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use regia_app::prelude::World;

    fn write_pid(dir: &Path, pid: u32) {
        std::fs::write(dir.join("endpoint.json"), format!(r#"{{"pid":{pid}}}"#)).expect("endpoint");
    }

    #[test]
    fn this_process_and_a_dead_pid_are_not_collisions() {
        let dir = regia_test_utils::unique_temp_dir("endpoint_self");
        write_pid(&dir, std::process::id());
        assert_eq!(conflicting_pid(&dir, None), None);
        write_pid(&dir, u32::MAX);
        assert_eq!(conflicting_pid(&dir, None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_set_agent_dir_suppresses_the_check() {
        let dir = regia_test_utils::unique_temp_dir("endpoint_override");
        write_pid(&dir, 1);
        assert_eq!(conflicting_pid(&dir, Some(OsString::from("isolated"))), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_endpoint_file_is_not_a_collision() {
        let dir = regia_test_utils::unique_temp_dir("endpoint_link");
        std::os::unix::fs::symlink("/tmp/regia-endpoint-not-a-file", dir.join("endpoint.json"))
            .expect("symlink");
        assert_eq!(conflicting_pid(&dir, None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_live_sleep_is_a_collision_and_a_zombie_is_not() {
        let dir = regia_test_utils::unique_temp_dir("endpoint_live");
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("sleep");
        // Kill the child if an assertion fails before the explicit wait.
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = KillOnDrop(child);
        let pid = child.0.id();
        write_pid(&dir, pid);
        assert_eq!(conflicting_pid(&dir, None), Some(pid));
        let _ = child.0.kill();
        // A zombie still answers signal 0. On Linux the `/proc` state must keep it from warning.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // The child is not reaped yet, so "does not run" can only mean a zombie.
            let zombie = || matches!(regia_platform::procfs::process_runs(pid), Ok(false));
            for _ in 0..100_000 {
                if zombie() {
                    break;
                }
                std::thread::yield_now();
            }
            if zombie() {
                assert_eq!(conflicting_pid(&dir, None), None);
            }
        }
        let _ = child.0.wait();
        assert_eq!(conflicting_pid(&dir, None), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hello_gains_the_object_only_when_the_resource_is_present() {
        let mut world = World::new();
        let mut value = json!({ "pid": 1 });
        attach_hello(&mut value, &world);
        assert!(value.get("endpoint_conflict").is_none());
        crate::contract::assert_result_named("agent.hello", &value);
        world.insert_resource(EndpointConflict {
            pid: 9,
            started_unix_ms: Some(1_700_000_000_000),
        });
        attach_hello(&mut value, &world);
        assert_eq!(value["endpoint_conflict"]["pid"], 9);
        assert_eq!(
            value["endpoint_conflict"]["started_unix_ms"],
            1_700_000_000_000_u64
        );
        crate::contract::assert_result_named("agent.hello", &value);
        let result = crate::schema::method("agent.hello").expect("schema").result;
        assert!(result.contains("endpoint_conflict: {"));
    }

    #[test]
    fn the_start_time_is_boot_time_plus_start_ticks() {
        let stat = "77 (a) b) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 250 20";
        assert_eq!(
            started_from_proc(stat, "cpu 1 2\nbtime 1000\nprocesses 5\n"),
            Some(1_002_500)
        );
        assert_eq!(started_from_proc(stat, "cpu 1 2\n"), None);
        assert_eq!(started_from_proc("77 (a) S 1", "btime 1000\n"), None);
    }

    #[test]
    fn without_proc_the_endpoint_file_dates_the_owner() {
        let dir = regia_test_utils::unique_temp_dir("endpoint_dated");
        write_pid(&dir, 4242);
        assert!(endpoint_written_unix_ms(&dir, 4242).is_some_and(|ms| ms > 1_700_000_000_000));
        assert_eq!(
            endpoint_written_unix_ms(&dir, 4243),
            None,
            "another process's file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_warning_names_both_pids_and_the_variable() {
        let other = EndpointConflict {
            pid: 40,
            started_unix_ms: Some(5_000),
        };
        let line = warning_line(&other, 41);
        assert!(line.contains("started_unix_ms 5000"), "{line}");
        assert!(line.contains("40"), "{line}");
        assert!(line.contains("41"), "{line}");
        assert!(line.contains("REGIA_AGENT_DIR"), "{line}");
    }
}
