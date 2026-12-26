// SPDX-License-Identifier: MPL-2.0
//! Warn when a second process advertises over a live `endpoint.json` (spec 41 § 14.5).
//!
//! The new process still replaces the file. The warning names both pids and `REGIA_AGENT_DIR`,
//! and [`attach_hello`] adds `endpoint_conflict: { pid }` to `agent.hello` only after this
//! process observed a live other pid at startup. A set `REGIA_AGENT_DIR` is not a collision:
//! each process then has its own agent directory.

use std::ffi::OsString;
use std::path::Path;

use regia_app::prelude::{Resource, World};
// Derive macros emit `bevy_ecs::...` paths; the prelude re-exports the crate under that name.
use regia_ecs::prelude::bevy_ecs;
use serde_json::{Value, json};

/// The other live pid named by `endpoint.json` when this process started.
#[derive(Resource, Debug, Clone, Copy)]
pub(crate) struct EndpointConflict {
    /// Process id in the file this process replaced.
    pub pid: u32,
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

/// Logs the collision and returns the other pid, or [`None`] when there is nothing to report.
pub(crate) fn observe(dir: &Path) -> Option<u32> {
    let pid = conflicting_pid(dir, regia_core::brand::env_var_os("REGIA_AGENT_DIR"))?;
    tracing::warn!(target: "regia_agent", "{}", warning_line(pid, std::process::id()));
    Some(pid)
}

/// The warning text: both pids and the variable that gives each process its own directory.
pub(crate) fn warning_line(other: u32, this: u32) -> String {
    format!(
        "agent endpoint collision: endpoint.json names live pid {other}; this process is pid {this}; \
         set REGIA_AGENT_DIR so each process has its own agent directory"
    )
}

/// Adds `endpoint_conflict` when startup observed one. The key stays absent otherwise.
pub(crate) fn attach_hello(value: &mut Value, world: &World) {
    let Some(conflict) = world.get_resource::<EndpointConflict>() else {
        return;
    };
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.insert("endpoint_conflict".to_owned(), json!({ "pid": conflict.pid }));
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

/// True when `pid` is not a zombie. Targets without `/proc` trust `kill(pid, 0)`.
#[cfg(all(unix, any(target_os = "linux", target_os = "android")))]
fn unix_not_zombie(pid: u32) -> bool {
    !matches!(proc_state(pid), Some(b'Z' | b'X') | None)
}

/// True when `pid` is not a zombie. Targets without `/proc` trust `kill(pid, 0)`.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
fn unix_not_zombie(_pid: u32) -> bool {
    true
}

/// `state` is the first field after the last `)` of `/proc/<pid>/stat` (the comm can contain `)`).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn proc_state(pid: u32) -> Option<u8> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = text.rsplit_once(')')?.1;
    rest.split_whitespace().next()?.bytes().next()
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
            for _ in 0..100_000 {
                if super::proc_state(pid) == Some(b'Z') {
                    break;
                }
                std::thread::yield_now();
            }
            if super::proc_state(pid) == Some(b'Z') {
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
        world.insert_resource(EndpointConflict { pid: 9 });
        attach_hello(&mut value, &world);
        assert_eq!(value["endpoint_conflict"]["pid"], 9);
        crate::contract::assert_result_named("agent.hello", &value);
        let result = crate::schema::method("agent.hello").expect("schema").result;
        assert!(result.contains("endpoint_conflict: {"));
    }

    #[test]
    fn the_warning_names_both_pids_and_the_variable() {
        let line = warning_line(40, 41);
        assert!(line.contains("40"), "{line}");
        assert!(line.contains("41"), "{line}");
        assert!(line.contains("REGIA_AGENT_DIR"), "{line}");
    }
}
