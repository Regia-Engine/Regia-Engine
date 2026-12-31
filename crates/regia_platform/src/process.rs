// SPDX-License-Identifier: MPL-2.0
//! Handles a child process or a re-executed image must not inherit (ADR-11031).
//!
//! On Unix a descriptor without close-on-exec (`FD_CLOEXEC`) passes through every `exec`: into a
//! spawned child and into the new image of a process that re-executes itself. Rust's standard
//! library opens everything with close-on-exec; some backends do not. gilrs-core 0.6 creates its
//! hotplug `epoll` and `eventfd` and opens gamepad devices without it, and cpal 0.18's ALSA host
//! makes its wake pipe with `pipe()`. An app that relaunches itself by `exec` (a menu and a game
//! that replace each other) gains one to three handles per round.
//!
//! The seal: [`seal_inheritable_handles`] sets close-on-exec on every descriptor above 2 that lacks
//! it, except the ones that were already open at start ([`record_startup_handles`]: what the
//! launcher passed on, Steam's runtime lock among them) and the ones a host marks with
//! [`keep_inheritable`]. Setting the flag changes nothing for this process: the backend keeps its
//! handle, and only an `exec` closes it. [`spawn`] and [`exec_self`] seal first.
//! [`crate::PlatformPlugin`] records the start-up set when it is built and seals once after
//! `Startup` and after each frame that announced a gamepad.
//!
//! Windows: a handle is inherited only when it was created inheritable, and the input (Windows
//! Gaming Input) and audio (WASAPI) backends create none; [`supported`] is `false`, the listing is
//! empty and the seal does nothing. There is no `exec` ([`exec_self`] returns `Unsupported`).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::process::{Child, Command};
use std::sync::{Mutex, OnceLock, PoisonError};

/// One open descriptor without close-on-exec.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct InheritableHandle {
    /// The descriptor number.
    pub fd: i32,
    /// What it refers to (`anon_inode:[eventfd]`, `pipe:[123]`, `/dev/input/event3`), when the
    /// system tells (Linux and Android); empty elsewhere.
    pub target: String,
    /// Open when [`record_startup_handles`] ran (inherited from the launcher): never sealed.
    pub at_startup: bool,
    /// Marked with [`keep_inheritable`]: never sealed.
    pub kept: bool,
}

/// What one [`seal_inheritable_handles`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct SealReport {
    /// Descriptors that got close-on-exec now.
    pub sealed: Vec<InheritableHandle>,
    /// Descriptors left inheritable on purpose (start-up set or [`keep_inheritable`]).
    pub left: Vec<InheritableHandle>,
}

/// The start-up set: descriptor number and the identity of what it referred to then (device and
/// inode), so a start-up descriptor that closed and whose number a backend reused is not taken
/// for the launcher's.
static STARTUP: OnceLock<BTreeMap<i32, (u64, u64)>> = OnceLock::new();
/// Descriptors marked with [`keep_inheritable`], keyed by descriptor number and open-file
/// identity `(dev, ino)` so a different file reusing the same number is sealed (ADR-11760).
static KEPT: Mutex<BTreeMap<i32, (u64, u64)>> = Mutex::new(BTreeMap::new());
static SEALED_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether this system has inheritable descriptors to seal (Unix: `true`; Windows: `false`).
#[must_use]
pub const fn supported() -> bool {
    cfg!(unix)
}

/// Records the descriptors open now as the start-up set, once per process (later calls return the
/// first set). Call it first thing in `main` for an exact set; [`crate::PlatformPlugin`] calls it
/// when it is built, before the input and audio plugins open their backends.
///
/// If reading the descriptor directory fails, the start-up set is not published and the next call
/// retries (ADR-11760).
///
/// # Errors
/// When the descriptor list cannot be read (`/proc/self/fd`, `/dev/fd`, or the count FreeBSD keeps).
pub fn record_startup_handles() -> io::Result<BTreeSet<i32>> {
    Ok(startup()?.keys().copied().collect())
}

fn startup() -> io::Result<&'static BTreeMap<i32, (u64, u64)>> {
    startup_with(&STARTUP, imp::open_fds, imp::identity)
}

fn startup_with(
    slot: &OnceLock<BTreeMap<i32, (u64, u64)>>,
    list: impl FnOnce() -> io::Result<Vec<i32>>,
    identity: impl Fn(i32) -> Option<(u64, u64)>,
) -> io::Result<&BTreeMap<i32, (u64, u64)>> {
    if let Some(existing) = slot.get() {
        return Ok(existing);
    }
    // A listed number without an identity is closed by now: the listing's own directory.
    let map: BTreeMap<i32, (u64, u64)> = list()?
        .into_iter()
        .filter_map(|fd| identity(fd).map(|id| (fd, id)))
        .collect();
    Ok(slot.get_or_init(|| map))
}

/// Marks `fd` as passed on deliberately: the seal leaves it inheritable while it still refers to
/// the same open file (device and inode). A closed or invalid descriptor is ignored and clears
/// any stale entry for that number (ADR-11760).
pub fn keep_inheritable(fd: i32) {
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(id) = imp::identity(fd) {
        kept.insert(fd, id);
    } else {
        kept.remove(&fd);
    }
}

/// Undoes [`keep_inheritable`].
pub fn forget_inheritable(fd: i32) {
    KEPT.lock().unwrap_or_else(PoisonError::into_inner).remove(&fd);
}

/// Descriptors sealed by every [`seal_inheritable_handles`] since start.
#[must_use]
pub fn sealed_total() -> u64 {
    SEALED_TOTAL.load(std::sync::atomic::Ordering::Relaxed)
}

/// How many descriptors this process has open. The count includes the one the listing itself holds
/// while it reads.
///
/// # Errors
/// When the descriptor list cannot be read (`/proc/self/fd` or `/dev/fd`), or `Unsupported` on a
/// system without descriptors.
pub fn open_descriptor_count() -> io::Result<usize> {
    if !supported() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this system has no descriptor list",
        ));
    }
    Ok(imp::open_fds()?.len())
}

/// Every open descriptor above 2 without close-on-exec, lowest first.
///
/// # Errors
/// When the descriptor list cannot be read (`/proc/self/fd`, `/dev/fd`, or the count FreeBSD keeps).
pub fn inheritable_handles() -> io::Result<Vec<InheritableHandle>> {
    let startup = startup()?;
    let kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let mut out = Vec::new();
    for fd in imp::open_fds()? {
        if fd <= 2 || imp::close_on_exec(fd) != Some(false) {
            continue;
        }
        let id = imp::identity(fd);
        out.push(InheritableHandle {
            fd,
            target: imp::target(fd),
            at_startup: id.is_some() && startup.get(&fd).copied() == id,
            kept: id.is_some() && kept.get(&fd).copied() == id,
        });
    }
    Ok(out)
}

/// Sets close-on-exec on every inheritable descriptor except the start-up set and the kept ones
/// (module docs). Idempotent; costs one directory listing and a few `fcntl` calls.
///
/// # Errors
/// When the descriptor list cannot be read; descriptors sealed before the failure stay sealed.
pub fn seal_inheritable_handles() -> io::Result<SealReport> {
    let mut report = SealReport::default();
    for handle in inheritable_handles()? {
        if handle.at_startup || handle.kept {
            report.left.push(handle);
        } else if imp::set_close_on_exec(handle.fd) {
            report.sealed.push(handle);
        }
    }
    if !report.sealed.is_empty() {
        SEALED_TOTAL.fetch_add(report.sealed.len() as u64, std::sync::atomic::Ordering::Relaxed);
        tracing::debug!(
            target: "regia_platform",
            sealed = report.sealed.len(),
            "set close-on-exec on backend handles"
        );
    }
    Ok(report)
}

/// Seals ([`seal_inheritable_handles`]) and spawns `command`: the child inherits only its stdio,
/// the start-up set and the kept descriptors.
///
/// # Errors
/// The seal's listing error, or the spawn's.
pub fn spawn(command: &mut Command) -> io::Result<Child> {
    seal_inheritable_handles()?;
    command.spawn()
}

/// Seals and replaces this process's image with `command` (Unix `exec`). Returns only on failure,
/// with the error. Windows has no `exec`: returns an `Unsupported` error and runs nothing (spawn
/// the next image with [`spawn`] and exit instead).
pub fn exec_self(mut command: Command) -> io::Error {
    if let Err(error) = seal_inheritable_handles() {
        return error;
    }
    imp::exec(&mut command)
}

/// `Last`: seals after a frame that announced a gamepad (gilrs opened its device) and once after
/// `Startup` (the input and audio backends are open by then).
pub(crate) fn seal_after_backend_opens(
    mut connected: regia_app::prelude::MessageReader<crate::GamepadConnected>,
    mut first: regia_app::prelude::Local<bool>,
) {
    let announced = connected.read().count() > 0;
    if !announced && *first {
        return;
    }
    *first = true;
    if let Err(error) = seal_inheritable_handles() {
        tracing::debug!(target: "regia_platform", "handle seal skipped: {error}");
    }
}

#[cfg(unix)]
mod imp {
    use std::io;
    use std::process::Command;

    #[cfg(target_os = "freebsd")]
    use crate::platform::freebsd::open_descriptors;

    /// The open descriptors of this process, in directory order: Linux and Android list them in
    /// `/proc/self/fd` (with link targets), macOS and iOS in `/dev/fd`.
    #[cfg(not(target_os = "freebsd"))]
    fn open_descriptors() -> io::Result<Vec<i32>> {
        let proc_list = std::path::Path::new("/proc/self/fd");
        let dir = if proc_list.is_dir() {
            proc_list
        } else {
            std::path::Path::new("/dev/fd")
        };
        Ok(std::fs::read_dir(dir)?
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().and_then(|name| name.parse().ok()))
            .collect())
    }

    /// Every open descriptor, lowest first.
    pub(super) fn open_fds() -> io::Result<Vec<i32>> {
        let mut fds = open_descriptors()?;
        fds.sort_unstable();
        // A directory listing's own descriptor is closed by now; `close_on_exec` drops it.
        Ok(fds)
    }

    /// Device and inode of the open file behind `fd`; `None` when `fd` is not open.
    pub(super) fn identity(fd: i32) -> Option<(u64, u64)> {
        use std::os::fd::FromRawFd;
        use std::os::unix::fs::MetadataExt;
        if fd < 0 {
            return None;
        }
        // SAFETY: the `File` only lends the number to one `fstat`, which fails with EBADF on a
        // closed descriptor; `ManuallyDrop` keeps it from closing a descriptor this code does not
        // own.
        let file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
        file.metadata().ok().map(|m| (m.dev(), m.ino()))
    }

    pub(super) fn target(fd: i32) -> String {
        std::fs::read_link(format!("/proc/self/fd/{fd}"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// `Some(true)` with close-on-exec, `Some(false)` without, `None` when `fd` is not open.
    pub(super) fn close_on_exec(fd: i32) -> Option<bool> {
        // SAFETY: F_GETFD reads the descriptor flags of an integer descriptor; a closed one fails
        // with EBADF and touches nothing.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        (flags >= 0).then_some(flags & libc::FD_CLOEXEC != 0)
    }

    pub(super) fn set_close_on_exec(fd: i32) -> bool {
        // SAFETY: as above; F_SETFD only changes the descriptor flag of `fd` (the open file and
        // its other users are untouched), and a descriptor closed meanwhile fails with EBADF.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            flags >= 0 && libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) == 0
        }
    }

    pub(super) fn exec(command: &mut Command) -> io::Error {
        use std::os::unix::process::CommandExt;
        command.exec()
    }
}

#[cfg(not(unix))]
mod imp {
    use std::io;
    use std::process::Command;

    pub(super) fn open_fds() -> io::Result<Vec<i32>> {
        Ok(Vec::new())
    }

    pub(super) fn identity(_fd: i32) -> Option<(u64, u64)> {
        None
    }

    pub(super) fn target(_fd: i32) -> String {
        String::new()
    }

    pub(super) fn close_on_exec(_fd: i32) -> Option<bool> {
        None
    }

    pub(super) fn set_close_on_exec(_fd: i32) -> bool {
        false
    }

    pub(super) fn exec(_command: &mut Command) -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "this system has no exec; spawn and exit instead",
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A pipe pair without close-on-exec, as cpal's ALSA wake pipe is made.
    fn leaky_pipe() -> [i32; 2] {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        fds
    }

    /// The tests that seal hold this: a seal flags every new inheritable descriptor in the
    /// process, so one test's seal could flag another's fresh pipe before that test lists it.
    static SEAL_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn seal_tests() -> std::sync::MutexGuard<'static, ()> {
        SEAL_TESTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn close(fd: i32) {
        // SAFETY: `fd` is a descriptor this test opened and closes once.
        unsafe { libc::close(fd) };
    }

    #[test]
    fn the_seal_flags_new_handles_and_leaves_startup_and_kept_ones() {
        let _serial = seal_tests();
        record_startup_handles().expect("startup handles");
        let [a, b] = leaky_pipe();
        keep_inheritable(b);
        let listed = inheritable_handles().expect("the descriptor list");
        let find = |fd| listed.iter().find(|h| h.fd == fd).cloned();
        let ha = find(a).expect("the new pipe end is listed");
        assert!(!ha.at_startup && !ha.kept);
        if cfg!(any(target_os = "linux", target_os = "android")) {
            assert!(ha.target.starts_with("pipe:"), "{}", ha.target);
        }
        assert!(find(b).expect("listed").kept);
        let report = seal_inheritable_handles().expect("seal");
        // Another test's app may have sealed `a` first; either way it is sealed now.
        assert!(!report.sealed.iter().any(|h| h.fd == b));
        assert!(report.left.iter().any(|h| h.fd == b));
        assert_eq!(imp::close_on_exec(a), Some(true));
        assert_eq!(imp::close_on_exec(b), Some(false));
        // Idempotent: nothing new to seal for `a`.
        assert!(
            !seal_inheritable_handles()
                .expect("seal")
                .sealed
                .iter()
                .any(|h| h.fd == a)
        );
        forget_inheritable(b);
        close(a);
        close(b);
    }

    #[test]
    fn a_reused_startup_number_is_not_a_startup_handle() {
        // A descriptor open at start that closes, and a new one that gets its number.
        let [a, b] = leaky_pipe();
        let mut map = BTreeMap::new();
        map.insert(a, imp::identity(a));
        close(a);
        close(b);
        let [c, d] = leaky_pipe();
        // `c` may or may not reuse `a`'s number; when it does, the identity tells them apart.
        if let Some(then) = map.get(&c).copied().flatten() {
            assert_ne!(Some(then), imp::identity(c), "a new pipe is another file");
        }
        close(c);
        close(d);
    }

    #[test]
    fn a_reused_kept_number_is_not_kept_and_gets_sealed() {
        let _serial = seal_tests();
        record_startup_handles().expect("startup handles");
        let [a, b] = leaky_pipe();
        keep_inheritable(a);
        assert!(
            inheritable_handles()
                .expect("descriptor list")
                .iter()
                .any(|h| h.fd == a && h.kept),
            "original kept fd is marked kept"
        );
        // Open a distinct pipe and atomically replace `a` with its read end (same fd number,
        // different file identity, FD_CLOEXEC cleared by dup2).
        let [c, d] = leaky_pipe();
        // SAFETY: `c` and `a` are open descriptors owned by this test; dup2 closes `a` and binds
        // that number to `c`'s open file description with FD_CLOEXEC cleared.
        assert_eq!(unsafe { libc::dup2(c, a) }, a);
        assert_eq!(imp::close_on_exec(a), Some(false));
        let report = seal_inheritable_handles().expect("seal");
        assert!(
            !report.left.iter().any(|h| h.fd == a),
            "reused fd must not be left unsealed: {report:?}"
        );
        assert_eq!(
            imp::close_on_exec(a),
            Some(true),
            "reused fd must receive FD_CLOEXEC"
        );
        forget_inheritable(a);
        close(a);
        close(b);
        close(c);
        close(d);
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[test]
    fn startup_does_not_cache_a_failed_listing_and_retries_next_call() {
        let slot: OnceLock<BTreeMap<i32, (u64, u64)>> = OnceLock::new();
        let failed = startup_with(
            &slot,
            || {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "proc unavailable",
                ))
            },
            |fd| Some((1, fd as u64)),
        );
        assert!(failed.is_err(), "listing failure must be returned to the caller");
        assert!(
            slot.get().is_none(),
            "failed descriptor listing must not publish an empty startup OnceLock"
        );
        let recovered = startup_with(&slot, || Ok(vec![7, 9]), |fd| Some((1, fd as u64)))
            .expect("retry succeeds once listing works");
        assert_eq!(recovered.get(&7), Some(&(1, 7)));
        assert_eq!(recovered.get(&9), Some(&(1, 9)));
        let cached = startup_with(
            &slot,
            || panic!("must return cached startup set without re-listing"),
            |_| panic!("must not re-stat after caching"),
        )
        .expect("cached startup set");
        assert_eq!(cached.get(&7), Some(&(1, 7)));
        assert_eq!(cached.get(&9), Some(&(1, 9)));
    }
}
