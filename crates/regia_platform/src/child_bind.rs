// SPDX-License-Identifier: MPL-2.0
//! Child processes that end with their parent (ADR-2682): the editor's play-in-editor server and
//! client processes must not outlive the editor, however it ends.
//!
//! - Linux: [`bind_to_parent`] sets the parent-death signal (`prctl(PR_SET_PDEATHSIG, SIGKILL)`) in
//!   the child before `exec`. The kernel sends it when the *thread* that spawned the child ends, so
//!   spawn from a thread that lives as long as the session (the editor's main thread).
//! - FreeBSD: [`bind_to_parent`] sets the same signal with `procctl(PROC_PDEATHSIG_CTL)`
//!   (ADR-15360). The kernel sends it when the parent *process* ends, whichever thread spawned the
//!   child.
//! - Windows: a [`ChildGroup`] is a job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`; the system
//!   closes the job's handle when the editor process ends, which ends every process in it.
//! - Elsewhere (macOS, Android): best effort; the owner kills its children on stop and on a clean
//!   exit ([`ChildGroup`] adds nothing).

use std::process::{Child, Command};

/// Asks the OS to end the process `cmd` starts when this process's spawning thread ends (Linux) or
/// when this process ends (FreeBSD); does nothing on other systems.
pub fn bind_to_parent(cmd: &mut Command) {
    imp::bind_to_parent(cmd);
}

/// Child processes that the OS ends when this process ends (a job object on Windows; nothing on
/// other systems, where [`bind_to_parent`] or the owner does it).
pub struct ChildGroup {
    inner: imp::Group,
}

impl std::fmt::Debug for ChildGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildGroup")
            .field("os_bound", &self.os_bound())
            .finish()
    }
}

impl Default for ChildGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl ChildGroup {
    /// A new group. On Windows a job object that could not be created leaves the group unbound
    /// ([`ChildGroup::os_bound`] is `false`); the owner's own kill still applies.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: imp::Group::new(),
        }
    }

    /// Puts `child` in the group.
    ///
    /// # Errors
    ///
    /// The OS refused (Windows `AssignProcessToJobObject`).
    pub fn add(&self, child: &Child) -> std::io::Result<()> {
        self.inner.add(child)
    }

    /// Spawns `cmd` already in the group (ADR-7548). On Windows the process is created suspended
    /// (`CREATE_SUSPENDED`; this replaces any creation flags set on `cmd`), assigned to the job,
    /// then resumed, so nothing it starts can run outside the job; a child the job refuses still
    /// runs (the owner's own kill applies, as with [`ChildGroup::add`]), and one that cannot be
    /// resumed is killed and reported. Elsewhere this is `spawn` then [`ChildGroup::add`].
    ///
    /// # Errors
    ///
    /// The spawn failed, or (Windows) the suspended child could not be resumed.
    pub fn spawn(&self, cmd: &mut Command) -> std::io::Result<Spawned> {
        self.inner.spawn(cmd)
    }

    /// Whether the OS ends this group's processes when this process ends: a job object on
    /// Windows, the parent-death signal of [`bind_to_parent`] on Linux and FreeBSD, neither
    /// elsewhere.
    #[must_use]
    pub fn os_bound(&self) -> bool {
        self.inner.os_bound()
    }

    /// Applies `limits` to the processes `cmd` starts through this group (ADR-15345). On Linux,
    /// FreeBSD, Android and macOS `cmd` gets a `pre_exec` hook that lowers `RLIMIT_AS` (memory) and
    /// `RLIMIT_CPU` (CPU time, `SIGXCPU` at the limit, `SIGKILL` a second later) in the child, each
    /// per process and never above the limit this process already has; macOS does not enforce
    /// `RLIMIT_AS`. On Windows the group's job object gets `JOB_OBJECT_LIMIT_JOB_MEMORY` and
    /// `JOB_OBJECT_LIMIT_JOB_TIME` (user time), counted across every process in the job. Call it
    /// before [`ChildGroup::spawn`]; an empty `limits` changes nothing.
    ///
    /// Returns whether the OS enforces at least one of the limits: `false` for an empty `limits`,
    /// a Windows group without a job object, and systems with neither mechanism.
    ///
    /// # Errors
    ///
    /// The OS refused the job limits (Windows `SetInformationJobObject`).
    pub fn limit(&self, cmd: &mut Command, limits: ProcessLimits) -> std::io::Result<bool> {
        if limits.is_empty() {
            return Ok(false);
        }
        self.inner.limit(cmd, limits)
    }
}

/// Resource limits for the processes of a [`ChildGroup`] ([`ChildGroup::limit`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessLimits {
    /// Most memory, in bytes: address space per process on Linux, FreeBSD, Android and macOS (not
    /// enforced on macOS), committed memory of the whole job on Windows.
    pub memory_bytes: Option<u64>,
    /// Most CPU time: per process on Linux, FreeBSD, Android and macOS (whole seconds, rounded up),
    /// the whole job's user time on Windows.
    pub cpu: Option<std::time::Duration>,
}

impl ProcessLimits {
    /// Whether no limit is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.memory_bytes.is_none() && self.cpu.is_none()
    }
}

/// Whether the child `child` has terminated, without reaping it (Linux and Android:
/// `waitid(P_PID, …, WEXITED | WNOHANG | WNOWAIT)`; ADR-15345). While it stays unreaped its pid,
/// and so its process group id, cannot be reused, so an owner that sees `Some(true)` may still
/// call [`kill_process_group`] on it to end the processes it left behind, then reap it. `None`
/// where the check is not available (other systems) or the call failed.
#[must_use]
pub fn exited_unreaped(child: &Child) -> Option<bool> {
    imp_kill::exited_unreaped(child)
}

/// A child [`ChildGroup::spawn`] started.
#[derive(Debug)]
pub struct Spawned {
    /// The running child.
    pub child: Child,
    /// Why the group could not take it (it runs outside the group), when it could not.
    pub outside: Option<std::io::Error>,
}

/// Sends `SIGKILL` to the process group `pgid` (Unix: `killpg`, no program run, no `PATH` lookup;
/// ADR-7548). A child spawned with `process_group(0)` leads the group whose id is its pid. Pass only
/// the group of a child you own and have not reaped: its pid, and so the group id, cannot be reused
/// before the child is waited for.
///
/// # Errors
///
/// `pgid` 0 or 1 (this process's own group, init) is refused as `InvalidInput`; an id outside
/// `pid_t` too; the OS refused (`ESRCH`: the group is gone). Unsupported elsewhere (Windows ends a
/// process tree with a [`ChildGroup`]).
pub fn kill_process_group(pgid: u32) -> std::io::Result<()> {
    imp_kill::kill_process_group(pgid)
}

/// Whether any live (non-zombie) process of the process group `pgid` still exists (Unix;
/// ADR-11634). Pass only the group of a child you own and have **not yet reaped**: while the
/// leader is unreaped (even as a zombie), the OS cannot reuse its pid as another process group's
/// id, and the zombie leader itself is ignored. After [`kill_process_group`] and before
/// `child.wait()`, poll this (bounded) until every member is dead, then reap the leader. `pgid` 0
/// or 1 and ids outside `pid_t` are `false`; always `false` where process groups are not used
/// (Windows).
#[must_use]
pub fn process_group_has_live_members(pgid: u32) -> bool {
    imp_kill::process_group_has_live_members(pgid)
}

/// Takes a listening TCP socket out of the listen state for every descriptor copy, waking any
/// blocked `accept` (ADR-11360). On Linux and Android this calls `shutdown(2)` on a cloned
/// descriptor; on macOS, where `shutdown(2)` returns `ENOTCONN` on an unconnected listener, it
/// calls `disconnectx(2)` (`SAE_ASSOCID_ANY`, `SAE_CONNID_ANY`). On Windows sockets are not
/// inherited across `Command::spawn`, so this is a no-op.
///
/// # Errors
///
/// The OS refused the teardown call (or cloning the descriptor failed on Linux/Android).
/// `Unsupported` on FreeBSD, where no call stops a listener for every descriptor copy
/// (`shutdown(2)` fails with `ENOTCONN` on a socket that is not connected, and there is no
/// `disconnectx`): the socket listens until its last copy closes, so wake a blocked `accept` with
/// a connection to the listener's own address.
pub fn shutdown_listener(listener: &std::net::TcpListener) -> std::io::Result<()> {
    imp_listener::shutdown_listener(listener)
}

#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos"
))]
mod imp_kill {
    fn group(pgid: u32) -> Option<libc::pid_t> {
        libc::pid_t::try_from(pgid).ok().filter(|&g| g > 1)
    }

    pub fn kill_process_group(pgid: u32) -> std::io::Result<()> {
        let group = group(pgid).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // SAFETY: `killpg` takes plain integers and touches no memory of this process; a positive
        // group id above 1 never names this process's own group (0) or init.
        if unsafe { libc::killpg(group, libc::SIGKILL) } == -1 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn exited_unreaped(child: &std::process::Child) -> Option<bool> {
        let pid = libc::id_t::try_from(child.id()).ok()?;
        // SAFETY: a zeroed `siginfo_t` is a valid out-buffer; `waitid` with WNOWAIT reads the
        // child's state without reaping it, and WNOHANG returns at once with `si_pid` 0 while the
        // child still runs.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            if libc::waitid(libc::P_PID, pid, &raw mut info, flags) != 0 {
                return None;
            }
            Some(info.si_pid() != 0)
        }
    }

    #[cfg(any(target_os = "freebsd", target_os = "macos"))]
    pub fn exited_unreaped(_child: &std::process::Child) -> Option<bool> {
        None
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn proc_stat_live_in_group(stat: &str, pgid: u32) -> bool {
        let Some((_, rest)) = stat.rsplit_once(") ") else {
            return false;
        };
        let mut fields = rest.split_ascii_whitespace();
        let Some(state) = fields.next().and_then(|s| s.as_bytes().first().copied()) else {
            return false;
        };
        if state == b'Z' || state == b'X' {
            return false;
        }
        let Some(_ppid) = fields.next() else {
            return false;
        };
        fields.next().and_then(|s| s.parse::<u32>().ok()) == Some(pgid)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn process_group_has_live_members(pgid: u32) -> bool {
        if group(pgid).is_none() {
            return false;
        }
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            if proc_stat_live_in_group(&stat, pgid) {
                return true;
            }
        }
        false
    }

    #[cfg(target_os = "freebsd")]
    pub fn process_group_has_live_members(pgid: u32) -> bool {
        group(pgid).is_some_and(crate::platform::freebsd::process_group_has_live_members)
    }

    #[cfg(target_os = "macos")]
    pub fn process_group_has_live_members(pgid: u32) -> bool {
        let Some(group) = group(pgid) else {
            return false;
        };
        // SAFETY: `proc_listpgrppids` with a null buffer returns the count of pids needed for
        // sizing the buffer without writing memory.
        let needed = unsafe { libc::proc_listpgrppids(group, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return false;
        }
        let pid_size = std::mem::size_of::<libc::pid_t>();
        let count = usize::try_from(needed).unwrap_or(0).saturating_add(16);
        let mut pids = vec![0 as libc::pid_t; count];
        let Ok(buf_bytes) = libc::c_int::try_from(count.saturating_mul(pid_size)) else {
            return false;
        };
        // SAFETY: `pids` is valid for `buf_bytes` bytes; `proc_listpgrppids` writes at most
        // `count` pids and returns the number of pids written (or <= 0 on error/empty).
        let written = unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), buf_bytes) };
        if written <= 0 {
            return false;
        }
        let n = usize::try_from(written).unwrap_or(0).min(pids.len());
        let info_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdshortinfo>()).unwrap_or(0);
        for &pid in &pids[..n] {
            if pid <= 0 {
                continue;
            }
            // SAFETY: `proc_bsdshortinfo` is a plain C struct; zero-initialization is sound.
            let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is valid for `info_size` bytes; `proc_pidinfo(PROC_PIDT_SHORTBSDINFO)`
            // writes at most `info_size` bytes and returns 0 with `ESRCH` for zombies.
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDT_SHORTBSDINFO,
                    0,
                    (&raw mut info).cast(),
                    info_size,
                )
            };
            if got >= info_size {
                if info.pbsi_status != libc::SZOMB {
                    return true;
                }
            } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
                return true;
            }
        }
        false
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos"
)))]
mod imp_kill {
    pub fn exited_unreaped(_child: &std::process::Child) -> Option<bool> {
        None
    }

    pub fn kill_process_group(_pgid: u32) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }

    pub fn process_group_has_live_members(_pgid: u32) -> bool {
        false
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp_listener {
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::os::fd::OwnedFd;

    pub fn shutdown_listener(listener: &TcpListener) -> std::io::Result<()> {
        let closer = TcpStream::from(OwnedFd::from(listener.try_clone()?));
        closer.shutdown(Shutdown::Both)
    }
}

#[cfg(target_os = "macos")]
mod imp_listener {
    use std::net::TcpListener;
    use std::os::fd::AsRawFd as _;

    pub fn shutdown_listener(listener: &TcpListener) -> std::io::Result<()> {
        // SAFETY: `listener` is a live socket descriptor borrowed for this call; `disconnectx`
        // takes plain integers and touches no memory of this process.
        if unsafe { libc::disconnectx(listener.as_raw_fd(), libc::SAE_ASSOCID_ANY, libc::SAE_CONNID_ANY) }
            == -1
        {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(target_os = "freebsd")]
mod imp_listener {
    use std::net::TcpListener;

    pub fn shutdown_listener(_listener: &TcpListener) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos"
)))]
mod imp_listener {
    use std::net::TcpListener;

    pub fn shutdown_listener(_listener: &TcpListener) -> std::io::Result<()> {
        Ok(())
    }
}

/// Installs a `pre_exec` hook on `cmd` that lowers the child's `RLIMIT_AS` and `RLIMIT_CPU`
/// (Linux, FreeBSD, Android, macOS). Each soft limit is clamped to the hard limit already in force, so the
/// call never needs privileges; the CPU hard limit sits one second above the soft one, so the
/// child gets `SIGXCPU` before the kernel's `SIGKILL`.
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos"
))]
fn rlimit_hook(cmd: &mut Command, limits: ProcessLimits) -> bool {
    use std::os::unix::process::CommandExt as _;
    let to_rlim = |v: u64| libc::rlim_t::try_from(v).unwrap_or(libc::RLIM_INFINITY);
    let memory = limits.memory_bytes.map(to_rlim);
    let cpu = limits
        .cpu
        .map(|d| to_rlim(d.as_secs().saturating_add(u64::from(d.subsec_nanos() > 0)).max(1)));
    // SAFETY: the closure runs in the child between fork and exec. It calls only `getrlimit` and
    // `setrlimit` (async-signal-safe system calls) on stack values, allocates nothing and takes no
    // lock; the errors it builds from raw OS codes do not allocate.
    unsafe {
        cmd.pre_exec(move || {
            let lower = |resource, soft: libc::rlim_t, slack: libc::rlim_t| -> std::io::Result<()> {
                let mut current = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(resource, &raw mut current) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let cap = current.rlim_max;
                let clamp = |v: libc::rlim_t| if cap == libc::RLIM_INFINITY { v } else { v.min(cap) };
                let wanted = libc::rlimit {
                    rlim_cur: clamp(soft),
                    rlim_max: clamp(soft.saturating_add(slack)),
                };
                if libc::setrlimit(resource, &raw const wanted) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            };
            if let Some(bytes) = memory {
                lower(libc::RLIMIT_AS, bytes, 0)?;
            }
            if let Some(secs) = cpu {
                lower(libc::RLIMIT_CPU, secs, 1)?;
            }
            Ok(())
        });
    }
    true
}

/// `spawn` then [`ChildGroup::add`] (every system but Windows).
#[cfg(not(windows))]
fn spawn_then_add(group: &imp::Group, cmd: &mut Command) -> std::io::Result<Spawned> {
    let child = cmd.spawn()?;
    let outside = group.add(&child).err();
    Ok(Spawned { child, outside })
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod imp {
    #[cfg(target_os = "linux")]
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    #[cfg(target_os = "freebsd")]
    pub fn bind_to_parent(cmd: &mut Command) {
        crate::platform::freebsd::bind_to_parent(cmd);
    }

    #[cfg(target_os = "linux")]
    pub fn bind_to_parent(cmd: &mut Command) {
        let parent = std::process::id();
        // SAFETY: the closure runs in the child between fork and exec. It calls only `prctl` and
        // `getppid` (async-signal-safe), allocates nothing and takes no lock; the errors it builds
        // from raw OS codes do not allocate either.
        unsafe {
            cmd.pre_exec(move || {
                // Every variadic argument is an unsigned long, as the kernel reads them.
                let signal = libc::SIGKILL as libc::c_ulong;
                let unused: libc::c_ulong = 0;
                if libc::prctl(libc::PR_SET_PDEATHSIG, signal, unused, unused, unused) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent died before `prctl`: the child was already re-parented, so no signal
                // would ever come. Refuse to start instead of running unbound.
                if u32::try_from(libc::getppid()).ok() != Some(parent) {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }

    pub struct Group;

    impl Group {
        pub fn new() -> Self {
            Self
        }

        pub fn add(&self, _child: &Child) -> std::io::Result<()> {
            Ok(())
        }

        pub fn spawn(&self, cmd: &mut Command) -> std::io::Result<super::Spawned> {
            super::spawn_then_add(self, cmd)
        }

        pub fn os_bound(&self) -> bool {
            true
        }

        pub fn limit(&self, cmd: &mut Command, limits: super::ProcessLimits) -> std::io::Result<bool> {
            Ok(super::rlimit_hook(cmd, limits))
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command};

    use std::os::windows::process::CommandExt as _;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_JOB_TIME,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    };

    pub fn bind_to_parent(_cmd: &mut Command) {}

    /// The job handle as an integer, so the group is `Send` and `Sync` (the handle is a kernel
    /// object reference, usable from any thread).
    pub struct Group {
        job: Option<isize>,
    }

    impl Group {
        pub fn new() -> Self {
            // SAFETY: plain Win32 calls with valid arguments: no security attributes, no name; the
            // limit structure is a zeroed POD with one flag set, passed with its own size.
            let job = unsafe {
                let job: HANDLE = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    None
                } else {
                    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                    let ok = SetInformationJobObject(
                        job,
                        JobObjectExtendedLimitInformation,
                        (&raw const info).cast(),
                        u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                            .unwrap_or(u32::MAX),
                    );
                    if ok == 0 {
                        CloseHandle(job);
                        None
                    } else {
                        Some(job as isize)
                    }
                }
            };
            Self { job }
        }

        pub fn add(&self, child: &Child) -> std::io::Result<()> {
            let Some(job) = self.job else {
                return Ok(());
            };
            // SAFETY: `job` is the live job handle this group owns; the child's handle is valid
            // while `child` is borrowed.
            let ok = unsafe { AssignProcessToJobObject(job as HANDLE, child.as_raw_handle() as HANDLE) };
            if ok == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        pub fn spawn(&self, cmd: &mut Command) -> std::io::Result<super::Spawned> {
            if self.job.is_none() {
                return Ok(super::Spawned {
                    child: cmd.spawn()?,
                    outside: None,
                });
            }
            // Suspended until it is in the job: a process it starts before the assignment would
            // run outside the job and outlive the group (ADR-7548).
            cmd.creation_flags(CREATE_SUSPENDED);
            let mut child = cmd.spawn()?;
            let outside = self.add(&child).err();
            if let Err(e) = resume_process(child.id()) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
            Ok(super::Spawned { child, outside })
        }

        pub fn os_bound(&self) -> bool {
            self.job.is_some()
        }

        pub fn limit(&self, _cmd: &mut Command, limits: super::ProcessLimits) -> std::io::Result<bool> {
            let Some(job) = self.job else {
                return Ok(false);
            };
            // SAFETY: `job` is the live job handle this group owns; the limit structure is a
            // zeroed POD with its flags and limits set, passed with its own size.
            let ok = unsafe {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if let Some(bytes) = limits.memory_bytes {
                    info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                    info.JobMemoryLimit = usize::try_from(bytes).unwrap_or(usize::MAX);
                }
                if let Some(cpu) = limits.cpu {
                    // The job's user time, in 100 ns units.
                    let ticks = i64::try_from(cpu.as_nanos() / 100).unwrap_or(i64::MAX).max(1);
                    info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_TIME;
                    info.BasicLimitInformation.PerJobUserTimeLimit = ticks;
                }
                SetInformationJobObject(
                    job as HANDLE,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
                        .unwrap_or(u32::MAX),
                )
            };
            if ok == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(true)
            }
        }
    }

    /// Resumes every thread of the suspended process `pid` (a process created suspended has one,
    /// its primary thread). The caller owns the unreaped child, so `pid` names it.
    fn resume_process(pid: u32) -> std::io::Result<()> {
        let entry_size = u32::try_from(std::mem::size_of::<THREADENTRY32>()).unwrap_or(u32::MAX);
        let owner_end = std::mem::offset_of!(THREADENTRY32, th32OwnerProcessID) + std::mem::size_of::<u32>();
        let mut resumed = 0_usize;
        let mut error = None;
        // SAFETY: the snapshot is a fresh handle closed once below; the entry is a zeroed POD
        // whose `dwSize` is set before every call, as Thread32First/Next require; each opened
        // thread handle gets one ResumeThread and is closed.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error());
            }
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = entry_size;
            let mut more = Thread32First(snapshot, &raw mut entry) != 0;
            while more {
                let complete = usize::try_from(entry.dwSize).is_ok_and(|size| size >= owner_end);
                if complete && entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if thread.is_null() {
                        error = Some(std::io::Error::last_os_error());
                    } else {
                        if ResumeThread(thread) == u32::MAX {
                            error = Some(std::io::Error::last_os_error());
                        } else {
                            resumed += 1;
                        }
                        CloseHandle(thread);
                    }
                }
                entry.dwSize = entry_size;
                more = Thread32Next(snapshot, &raw mut entry) != 0;
            }
            CloseHandle(snapshot);
        }
        match (resumed, error) {
            (0, Some(e)) => Err(e),
            (0, None) => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "the suspended child has no thread to resume",
            )),
            _ => Ok(()),
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            if let Some(job) = self.job.take() {
                // SAFETY: the group owns this handle and closes it once; closing ends the job's
                // processes (KILL_ON_JOB_CLOSE), which the owner has already stopped.
                unsafe {
                    CloseHandle(job as HANDLE);
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", windows)))]
mod imp {
    use std::process::{Child, Command};

    pub fn bind_to_parent(_cmd: &mut Command) {}

    pub struct Group;

    impl Group {
        pub fn new() -> Self {
            Self
        }

        pub fn add(&self, _child: &Child) -> std::io::Result<()> {
            Ok(())
        }

        pub fn spawn(&self, cmd: &mut Command) -> std::io::Result<super::Spawned> {
            super::spawn_then_add(self, cmd)
        }

        pub fn os_bound(&self) -> bool {
            false
        }

        #[cfg(any(target_os = "android", target_os = "macos"))]
        pub fn limit(&self, cmd: &mut Command, limits: super::ProcessLimits) -> std::io::Result<bool> {
            Ok(super::rlimit_hook(cmd, limits))
        }

        #[cfg(not(any(target_os = "android", target_os = "macos")))]
        pub fn limit(&self, _cmd: &mut Command, _limits: super::ProcessLimits) -> std::io::Result<bool> {
            Ok(false)
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "freebsd")))]
mod tests {
    use super::*;

    /// A bound child starts and runs normally; the binding only adds the death signal.
    #[test]
    fn a_bound_child_runs() {
        let mut cmd = Command::new("true");
        bind_to_parent(&mut cmd);
        let status = cmd.status().expect("run true");
        assert!(status.success());
        let group = ChildGroup::new();
        assert!(group.os_bound());
    }

    /// Whether `pid` is gone or a zombie (not running any more).
    #[cfg(target_os = "linux")]
    fn not_running(pid: &str) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z') || rest.starts_with('X')),
        }
    }

    /// `ChildGroup::spawn` runs the child (ADR-7548), and `kill_process_group` ends the group the
    /// child leads, grandchildren included, without running a `kill` program.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_group_spawned_child_runs_and_its_process_group_is_killed() {
        use std::io::BufRead as _;
        use std::os::unix::process::CommandExt as _;

        let group = ChildGroup::new();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 100000 & echo $!; wait"])
            .stdout(std::process::Stdio::piped())
            .process_group(0);
        let Spawned { mut child, outside } = group.spawn(&mut cmd).expect("spawn sh");
        assert!(outside.is_none(), "{outside:?}");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = std::io::BufReader::new(stdout);
        let mut grandchild = String::new();
        reader.read_line(&mut grandchild).expect("the grandchild's pid");
        let grandchild = grandchild.trim().to_owned();
        assert!(!not_running(&grandchild), "the grandchild runs");

        kill_process_group(child.id()).expect("killpg");
        let status = child.wait().expect("reap");
        assert!(!status.success(), "{status}");
        // The grandchild holds the stdout pipe too: the pipe ends only when it is dead. The
        // channel's bound is a hang guard for a broken kill, never a timing assert.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut rest = Vec::new();
            let _ = std::io::Read::read_to_end(&mut reader, &mut rest);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(120)).is_ok(),
            "the grandchild in the child's group was killed"
        );
    }

    /// Group 0 (this process's own) and 1 are never signalled.
    #[test]
    fn own_and_init_groups_are_refused() {
        for pgid in [0, 1, u32::MAX] {
            let err = kill_process_group(pgid).expect_err("refused");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{pgid}");
        }
    }

    /// `ChildGroup::limit` lowers the child's address-space and CPU-time limits (ADR-15345):
    /// the shell reports them in KiB and seconds.
    #[test]
    fn group_limits_reach_the_child() {
        let group = ChildGroup::new();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "ulimit -v; ulimit -t"]);
        let limits = ProcessLimits {
            memory_bytes: Some(512 * 1024 * 1024),
            cpu: Some(std::time::Duration::from_millis(29_500)),
        };
        assert!(
            group.limit(&mut cmd, limits).expect("limits"),
            "enforced on Linux"
        );
        let out = cmd.output().expect("run sh");
        assert!(out.status.success(), "{out:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, ["524288", "30"], "{text}");
        assert!(
            !ChildGroup::new()
                .limit(&mut Command::new("true"), ProcessLimits::default())
                .expect("empty")
        );
    }

    /// `exited_unreaped` sees a child end without reaping it: the exit status is still there for
    /// `wait` afterwards.
    #[test]
    fn an_exited_child_is_seen_before_it_is_reaped() {
        use std::io::Write as _;

        let mut child = Command::new("sh")
            .args(["-c", "read line; exit 7"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn sh");
        assert_eq!(exited_unreaped(&child), Some(false), "still running");
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(b"go\n").expect("write");
        drop(stdin);
        // Bounded only to turn a hang into a failure.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while exited_unreaped(&child) != Some(true) {
            assert!(std::time::Instant::now() < deadline, "the child never exited");
            std::thread::yield_now();
        }
        assert_eq!(exited_unreaped(&child), Some(true), "peeking twice does not reap");
        let status = child.wait().expect("reap");
        assert_eq!(status.code(), Some(7));
    }
}

// `test` sits in its own attribute: `xtask/tests/unsafe_policy.rs` tells test items by the opening
// text of their cfg attribute, and rustfmt breaks that text when the predicate is this long.
#[cfg(test)]
#[cfg(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "macos"
))]
mod unix_group_tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn is_zombie(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(") ")
                    .map(|(_, rest)| rest.starts_with('Z') || rest.starts_with('X'))
            })
            .unwrap_or(false)
    }

    #[cfg(target_os = "freebsd")]
    fn is_zombie(pid: u32) -> bool {
        crate::platform::freebsd::is_zombie(pid)
    }

    #[cfg(target_os = "macos")]
    fn is_zombie(pid: u32) -> bool {
        let Ok(pid) = libc::c_int::try_from(pid) else {
            return false;
        };
        let info_size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdshortinfo>()).unwrap_or(0);
        // SAFETY: `proc_bsdshortinfo` is a plain C struct; zero-initialization is sound.
        let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is valid for `info_size` bytes; for an unreaped child we own,
        // `proc_pidinfo` returns 0 with `ESRCH` once it becomes a zombie (or `SZOMB`).
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                (&raw mut info).cast(),
                info_size,
            )
        };
        if got >= info_size {
            info.pbsi_status == libc::SZOMB
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
    }

    /// Sampling the process group while the leader is still an unreaped zombie
    /// (so its pid cannot be reused by a stranger) must report no live members once only the
    /// zombie leader remains.
    #[test]
    fn a_zombie_leader_with_no_other_members_is_reported_gone_before_reap() {
        use std::os::unix::process::CommandExt as _;

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 0"]).process_group(0);
        let mut child = cmd.spawn().expect("spawn sh");
        let leader = child.id();
        let became_zombie = (0..24_000).any(|_| {
            if is_zombie(leader) {
                true
            } else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                false
            }
        });
        assert!(became_zombie, "child became an unreaped zombie");
        let reported_live = process_group_has_live_members(leader);
        let status = child.wait().expect("reap");
        assert!(status.success(), "{status}");
        assert!(
            !reported_live,
            "an unreaped zombie leader with no other members must be reported gone before reap"
        );
    }

    /// `process_group_has_live_members` (ADR-11634) sees a live group, still sees a live
    /// grandchild while the leader is an unreaped zombie, and reports the group gone once every
    /// member has died — all **before** the leader is reaped, so its pid cannot be reused.
    #[test]
    fn a_killed_group_is_reported_gone_before_reaping_its_leader() {
        use std::io::BufRead as _;
        use std::os::unix::process::CommandExt as _;

        for pgid in [0, 1, u32::MAX] {
            assert!(!process_group_has_live_members(pgid), "{pgid}");
        }
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 100000 & echo $!; wait"])
            .stdout(std::process::Stdio::piped())
            .process_group(0);
        let mut child = cmd.spawn().expect("spawn sh");
        let mut reader = std::io::BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut grandchild = String::new();
        reader.read_line(&mut grandchild).expect("the grandchild's pid");
        let leader = child.id();
        assert!(process_group_has_live_members(leader), "the group runs");

        // Leader exits and becomes an unreaped zombie while its orphan grandchild still runs.
        let mut leader_only = Command::new("sh");
        leader_only
            .args(["-c", "sleep 100000 & echo $!"])
            .stdout(std::process::Stdio::piped())
            .process_group(0);
        let mut short = leader_only.spawn().expect("spawn short sh");
        let mut orphan = String::new();
        std::io::BufReader::new(short.stdout.take().expect("piped stdout"))
            .read_line(&mut orphan)
            .expect("the orphan's pid");
        let short_group = short.id();
        let short_zombie = (0..24_000).any(|_| {
            if is_zombie(short_group) {
                true
            } else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                false
            }
        });
        assert!(short_zombie, "short leader became an unreaped zombie");
        assert!(
            process_group_has_live_members(short_group),
            "an unreaped zombie leader's group still has a live orphan"
        );
        kill_process_group(short_group).expect("killpg the orphan's group");
        kill_process_group(leader).expect("killpg");

        let gone = |group: u32| {
            (0..24_000).any(|_| {
                if process_group_has_live_members(group) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    false
                } else {
                    true
                }
            })
        };
        assert!(
            gone(leader),
            "the killed group is reported gone before reaping its leader"
        );
        assert!(
            gone(short_group),
            "the orphan's killed group is reported gone before reaping its leader"
        );
        // Reap both leaders only after polling finished so their pids could never be reused.
        child.wait().expect("reap");
        short.wait().expect("reap short");
    }

    /// ADR-11360: `shutdown_listener` stops a listening socket from accepting
    /// connections even while a cloned descriptor (as held by a concurrently forked child before
    /// `exec`) is still open — on Linux, Android and macOS.
    #[cfg(not(target_os = "freebsd"))]
    #[test]
    fn shutdown_listener_stops_accepting_while_a_descriptor_copy_lives() {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let forked_copy = listener.try_clone().expect("clone listener");
        shutdown_listener(&listener).expect("shutdown_listener");
        drop(listener);
        assert!(
            std::net::TcpStream::connect(addr).is_err(),
            "a live descriptor copy does not keep a shut-down listener accepting"
        );
        drop(forked_copy);
    }

    /// FreeBSD cannot stop a listener for every descriptor copy: the call says so instead of
    /// reporting a teardown that did not happen, and the listener still accepts.
    #[cfg(target_os = "freebsd")]
    #[test]
    fn shutdown_listener_reports_unsupported_and_leaves_the_listener_accepting() {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let err = shutdown_listener(&listener).expect_err("no teardown call on FreeBSD");
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        assert!(
            std::net::TcpStream::connect(addr).is_ok(),
            "the listener still accepts"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// A child spawned into the group was created suspended and resumed (ADR-7548): it runs to its
    /// own exit code.
    #[test]
    fn a_suspended_spawn_is_resumed_and_runs() {
        let group = ChildGroup::new();
        assert!(group.os_bound());
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "exit 7"]);
        let Spawned { mut child, outside } = group.spawn(&mut cmd).expect("spawn cmd");
        assert!(outside.is_none(), "{outside:?}");
        assert_eq!(child.wait().expect("wait").code(), Some(7));
    }

    /// Closing the group ends the child and what it started (`ping` under `cmd`): the tree is in
    /// the job from its first instruction. `ping` inherits the stdout pipe, so the pipe ends only
    /// when the grandchild is dead too (a job closed with `KILL_ON_JOB_CLOSE` ends its processes
    /// with exit code 0, so the exit status proves nothing). The channel's bound is a hang guard.
    #[test]
    fn dropping_the_group_ends_a_spawned_tree() {
        use std::io::BufRead as _;

        let group = ChildGroup::new();
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "ping -n 100000 127.0.0.1"])
            .stdout(std::process::Stdio::piped());
        let Spawned { mut child, outside } = group.spawn(&mut cmd).expect("spawn cmd");
        assert!(outside.is_none(), "{outside:?}");
        let mut reader = std::io::BufReader::new(child.stdout.take().expect("piped stdout"));
        // `ping` (the grandchild) is running once it prints its header.
        let mut line = String::new();
        while !line.contains("127.0.0.1") {
            line.clear();
            assert!(
                reader.read_line(&mut line).expect("read") > 0,
                "ping printed nothing"
            );
        }
        drop(group);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut rest = Vec::new();
            let _ = std::io::Read::read_to_end(&mut reader, &mut rest);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(120)).is_ok(),
            "closing the group ended cmd and the ping it started"
        );
        child.wait().expect("reap");
    }
}
