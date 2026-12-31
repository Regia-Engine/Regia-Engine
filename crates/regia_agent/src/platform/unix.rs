// SPDX-License-Identifier: MPL-2.0
//! The Unix domain socket of the agent's local transport (spec 23 § 2): the listener thread,
//! the owner-only socket file, and the client stream. Shared by Linux, FreeBSD and macOS; selected by
//! `platform/mod.rs` (`docs/04-conventions.md` § 8).

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "android"))]
use std::time::Instant;

use crossbeam_channel::bounded;

use crate::endpoint_conflict::{EndpointConflict, SocketHeld};
use crate::local::{self, LocalServer};
use crate::render_out::RenderOutBoard;
use crate::server::{self, INBOX_CAPACITY, Inbound};
use crate::transport::ListenerRules;

/// The socket file's name inside the agent directory.
pub(crate) const SOCKET_NAME: &str = "agent.sock";

/// `sizeof(sun_path)`, 108 on Linux and 104 on FreeBSD and macOS: a socket path must be shorter
/// than this (its terminating NUL fits in it).
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const SUN_PATH_MAX: usize = 104;
#[cfg(any(target_os = "linux", target_os = "android"))]
const SUN_PATH_MAX: usize = 108;

/// The account's private runtime directory a socket can fall back to when the agent directory's
/// path is too long (ADR-7335): `$TMPDIR` on macOS (per user, under `/var/folders`), and
/// `$XDG_RUNTIME_DIR` on Linux and FreeBSD. Only an absolute path is taken.
fn private_runtime_dir() -> Option<PathBuf> {
    let name = if cfg!(target_os = "macos") {
        "TMPDIR"
    } else {
        "XDG_RUNTIME_DIR"
    };
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// FNV-1a over the agent directory's path bytes: the fallback directory's name, the same for the
/// same agent directory on every start.
fn dir_key(dir: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    dir.as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// Where the socket of the agent directory `dir` (absolute) binds: `<dir>/agent.sock` when that
/// path fits in `sun_path`; otherwise `<short>/regia-agent-<key>/agent.sock` in the private runtime
/// directory `short`, returned with that directory (ADR-7335). `key` is `dir_key` of `dir`'s
/// canonical path, so every spelling of one directory (macOS: `/var` and `/private/var`) gets the
/// same fallback. On macOS `sun_path` holds 104
/// bytes, so a project a few folders deep under `$TMPDIR` or `~/Library` could not bind its socket
/// and lost the local transport. `None`: no path fits.
fn socket_path(dir: &Path, key: u64, short: Option<&Path>) -> Option<(PathBuf, Option<PathBuf>)> {
    let fits = |path: &Path| path.as_os_str().len() < SUN_PATH_MAX;
    let direct = dir.join(SOCKET_NAME);
    if fits(&direct) {
        return Some((direct, None));
    }
    let fallback = fallback_dir(short?, key);
    let path = fallback.join(SOCKET_NAME);
    fits(&path).then_some((path, Some(fallback)))
}

/// The fallback directory of the agent directory whose canonical path has `key` (`dir_key`).
fn fallback_dir(base: &Path, key: u64) -> PathBuf {
    base.join(format!("regia-agent-{key:016x}"))
}

/// The fallback directory a server of the agent directory `dir` binds its socket in when
/// `<dir>/agent.sock` is too long, for a client checking an advertisement (ADR-7335). `None`: no
/// private runtime directory, or `dir` does not resolve.
pub(crate) fn fallback_socket_dir(dir: &Path) -> Option<PathBuf> {
    let base = private_runtime_dir()?;
    let key = dir_key(&fs::canonicalize(dir).ok()?);
    Some(fallback_dir(&base, key))
}

/// Creates (or keeps) the fallback directory `fallback` inside `base`, owner-only. `base` must be
/// a directory no other account can write into (mode `0o077` clear), so nobody else can have
/// made `fallback` first or swap it later.
fn prepare_fallback(base: &Path, fallback: &Path) -> io::Result<()> {
    let meta = base.symlink_metadata()?;
    if !meta.is_dir() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: not a private directory for the agent socket", base.display()),
        ));
    }
    crate::endpoint::prepare_dir(fallback)?;
    let made = fallback.symlink_metadata()?;
    if !made.is_dir() || made.uid() != meta.uid() || made.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: not an owner-only directory", fallback.display()),
        ));
    }
    Ok(())
}

/// Which socket file a listener bound: device and inode, read right after `bind`. A path
/// that later holds another socket (a successor re-bound it after ours was unlinked) is not
/// ours any more, so cleanup leaves it alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    dev: u64,
    ino: u64,
}

impl Identity {
    fn of(path: &Path) -> io::Result<Self> {
        let meta = path.symlink_metadata()?;
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    /// Whether `address` still names the socket file this identity was read from.
    pub(crate) fn is_current(&self, address: &str) -> bool {
        Self::of(Path::new(address)).is_ok_and(|now| now == *self)
    }
}

/// Removes the socket file when the server is dropped — only while the path still holds this
/// server's socket — so a later start never meets a stale file of its own and a successor's
/// socket is never removed.
pub(crate) struct Guard {
    path: PathBuf,
    identity: Identity,
    /// The fallback directory the socket was bound in (ADR-7335), removed with it when empty.
    fallback: Option<PathBuf>,
    _registration: local::Registration,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(address) = self.path.to_str()
            && self.identity.is_current(address)
        {
            let _ = fs::remove_file(&self.path);
            if let Some(fallback) = &self.fallback {
                // Only an empty directory goes; a successor's socket keeps it.
                let _ = fs::remove_dir(fallback);
            }
        }
    }
}

/// The client side of the local transport.
pub(crate) struct LocalStream(pub(crate) UnixStream);

impl LocalStream {
    /// Keeps a shutdown handle so a maker can close an idle connection from another thread.
    pub(crate) fn disconnect_handle(&self) -> io::Result<Arc<dyn Fn() + Send + Sync>> {
        let socket = self.0.try_clone()?;
        Ok(Arc::new(move || {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }))
    }

    pub(crate) fn connect(address: &str) -> io::Result<Self> {
        Ok(Self(connect_within(
            Path::new(address),
            server::HANDSHAKE_TIMEOUT,
        )?))
    }

    /// Sets the socket read timeout: the current deadline on the server side (re-armed before
    /// each read with the time left), the caller's read timeout on the client side.
    pub(crate) fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(timeout)
    }

    /// Sets the socket write timeout: the reply deadline on the server side.
    pub(crate) fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(timeout)
    }
}

impl io::Read for LocalStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        io::Read::read(&mut self.0, buf)
    }
}

impl io::Write for LocalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        io::Write::write(&mut self.0, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        io::Write::flush(&mut self.0)
    }
}

/// Binds `<dir>/agent.sock` (owner-only) and accepts connections in the background. When that path
/// is too long for `sun_path`, the socket binds in an owner-only directory of the account's private
/// runtime directory instead (`socket_path`, ADR-7335); the advertised address names it either way.
///
/// A leftover socket file from a crashed run (nothing listens on it: a connect is refused) is
/// removed; a socket another listener still serves is left alone and the start fails with
/// [`io::ErrorKind::AddrInUse`] (a second app in the same project uses its WebSocket URL);
/// anything else — a user's file, a symlink — is refused, never unlinked. The agent directory
/// is created or kept owner-only by [`crate::endpoint::prepare_dir`], so only the owner can
/// reach the socket in the first place.
pub(crate) fn start_with_rules(
    token: String,
    dir: &Path,
    board: Option<RenderOutBoard>,
    rules: ListenerRules,
) -> io::Result<Option<LocalServer>> {
    crate::endpoint::prepare_dir(dir)?;
    let dir = std::path::absolute(dir)?;
    let key = dir_key(&fs::canonicalize(&dir)?);
    let base = private_runtime_dir();
    let (path, fallback) = socket_path(&dir, key, base.as_deref()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{}: the socket path is too long and no private runtime directory takes it",
                dir.display()
            ),
        )
    })?;
    if let (Some(fallback), Some(base)) = (&fallback, &base) {
        prepare_fallback(base, fallback)?;
    }
    remove_dead_socket(&path)?;
    let listener = UnixListener::bind(&path)?;
    // The directory is 0700; the socket itself is 0600 so tools that list sockets do not
    // advertise it to other accounts either.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let identity = Identity::of(&path)?;
    let address = path.display().to_string();
    let (tx, rx) = bounded(INBOX_CAPACITY);
    let stats = rules.stats.clone();
    let spawned = std::thread::Builder::new()
        .name("regia-agent-local-accept".into())
        .spawn({
            let address = address.clone();
            move || accept_loop(listener, token, address, tx, board, rules)
        });
    spawned?;
    Ok(Some(LocalServer {
        address: address.clone(),
        inbox: rx,
        stats,
        _guard: Guard {
            path,
            identity,
            fallback,
            _registration: local::Registration::new(address, identity),
        },
    }))
}

/// Clears the socket path for `bind`: absent is fine; a socket nothing listens on (the
/// connect probe is refused) is a crashed run's and is removed; a live socket is another
/// listener's ([`io::ErrorKind::AddrInUse`]); a non-socket is refused.
fn remove_dead_socket(path: &Path) -> io::Result<()> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if !meta.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: exists and is not a socket", path.display()),
        ));
    }
    let held = |owner: Option<u32>| {
        let owner =
            owner.map(|pid| EndpointConflict::of(pid, path.parent().unwrap_or_else(|| Path::new("."))));
        let path = path.to_path_buf();
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            SocketHeld { path, owner },
        ))
    };
    match connect_within(path, crate::server::HANDSHAKE_TIMEOUT) {
        // The probe connection closes at once; the live server reads a clean EOF.
        Ok(stream) => held(listener_pid(&stream)),
        // The listener exists and its queue is full: held, by a process that accepts nothing.
        Err(err) if err.kind() == io::ErrorKind::TimedOut => held(None),
        Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path),
        Err(err) => Err(err),
    }
}

fn accepts_nothing(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("{}: the listener accepts no connection", path.display()),
    )
}

/// Connects to `path`, waiting at most `timeout`: `connect` blocks while the listener's queue is full.
///
/// Linux applies a socket's send timeout to that wait and then fails with `EAGAIN` (`socket(7)`,
/// `SO_SNDTIMEO`). std opens and connects a stream in one call, so the socket is opened here to set the
/// timeout in between. A nonblocking socket does not help: its `connect` fails at once, and `poll` does
/// not wait for room in the queue.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn connect_within(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    #![allow(unsafe_code)] // std cannot open a stream socket without connecting it.
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    const AF_UNIX: u16 = 1;
    const SOCK_STREAM: i32 = 1;
    const SOCK_CLOEXEC: i32 = 0o2_000_000;

    /// `struct sockaddr_un` (`unix(7)`).
    #[repr(C)]
    struct Address {
        family: u16,
        path: [u8; SUN_PATH_MAX],
    }

    // SAFETY: the POSIX signatures of `socket(2)` and `connect(2)`; `int` and `socklen_t` are 32-bit on
    // every Unix target, and a pointer to `sockaddr_un` stands for the `sockaddr` pointer.
    unsafe extern "C" {
        fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
        fn connect(fd: i32, address: *const Address, len: u32) -> i32;
    }

    let name = path.as_os_str().as_bytes();
    if name.is_empty() || name.len() >= SUN_PATH_MAX || name.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: not a usable socket path", path.display()),
        ));
    }
    let mut address = Address {
        family: AF_UNIX,
        path: [0; SUN_PATH_MAX],
    };
    address.path[..name.len()].copy_from_slice(name);
    let len = u32::try_from(size_of::<Address>()).map_err(io::Error::other)?;

    // SAFETY: the call takes no pointers.
    let fd = unsafe { socket(i32::from(AF_UNIX), SOCK_STREAM | SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a new open descriptor that nothing else owns.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(accepts_nothing(path));
        }
        stream.set_write_timeout(Some(left))?;
        // SAFETY: the descriptor is open for the call, and `address` is a whole `sockaddr_un` of `len`
        // bytes whose path ends in a NUL.
        if unsafe { connect(stream.as_raw_fd(), &raw const address, len) } == 0 {
            stream.set_write_timeout(None)?;
            return Ok(stream);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::WouldBlock => return Err(accepts_nothing(path)),
            // A signal ends the wait early; the socket is still unconnected.
            io::ErrorKind::Interrupted => {}
            _ => return Err(err),
        }
    }
}

/// The name of the thread a `connect` without a timeout of its own waits on: within the 15 bytes the
/// Linux kernel keeps, and unlike the names of the server's connection threads.
#[cfg(any(
    all(test, target_os = "linux"),
    not(any(target_os = "linux", target_os = "android"))
))]
const CONNECT_THREAD: &str = "agent-uds-dial";

/// Connects to `path`, waiting at most `timeout`; std has no timeout for `connect`. The helper thread
/// ends when its `connect` returns.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn connect_within(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    let target = path.to_path_buf();
    std::thread::Builder::new()
        .name(CONNECT_THREAD.into())
        .spawn(move || {
            let _ = tx.send(UnixStream::connect(target));
        })?;
    rx.recv_timeout(timeout)
        .unwrap_or_else(|_| Err(accepts_nothing(path)))
}

/// The process that listens on the other end of a connected `stream`.
fn listener_pid(stream: &UnixStream) -> Option<u32> {
    #![allow(unsafe_code)] // std's peer credentials are unstable.
    use std::os::fd::AsRawFd;

    // SAFETY: the POSIX signature of `getsockopt(2)`; `int` and `socklen_t` are 32-bit on every Unix
    // target, and a pointer to the option's `int`s stands for its `void *` buffer.
    unsafe extern "C" {
        fn getsockopt(fd: i32, level: i32, name: i32, value: *mut i32, len: *mut u32) -> i32;
    }
    // `SOL_SOCKET`/`SO_PEERCRED` fills `struct ucred { pid, uid, gid }`.
    #[cfg(target_os = "linux")]
    const OPTION: (i32, i32) = (1, 17);
    // `SOL_LOCAL`/`LOCAL_PEERCRED` fills `struct xucred` (`unix(4)`), 88 bytes on a 64-bit kernel.
    #[cfg(target_os = "freebsd")]
    const OPTION: (i32, i32) = (0, 1);
    // `SOL_LOCAL`/`LOCAL_PEERPID` fills one `pid_t`.
    #[cfg(target_os = "macos")]
    const OPTION: (i32, i32) = (0, 2);
    /// The answer's size in `i32`s, and which of them is the process id.
    #[cfg(target_os = "freebsd")]
    const ANSWER: (usize, usize) = (22, 20);
    #[cfg(not(target_os = "freebsd"))]
    const ANSWER: (usize, usize) = (3, 0);
    let mut value = [0_i32; ANSWER.0];
    let mut len = u32::try_from(size_of_val(&value)).ok()?;
    // SAFETY: the descriptor is open for the call, and `len` is the size in bytes of `value`, which
    // every option's answer fits into.
    let rc = unsafe {
        getsockopt(
            stream.as_raw_fd(),
            OPTION.0,
            OPTION.1,
            value.as_mut_ptr(),
            &mut len,
        )
    };
    (rc == 0)
        .then(|| u32::try_from(value[ANSWER.1]).ok())
        .flatten()
        .filter(|pid| *pid != 0)
}

fn accept_loop(
    listener: UnixListener,
    token: String,
    address: String,
    tx: crossbeam_channel::Sender<Inbound>,
    board: Option<RenderOutBoard>,
    rules: ListenerRules,
) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let Some(slot) = rules.admit("local") else {
                    rules.refuse(move |why| local::refuse_over_cap(LocalStream(stream), why));
                    continue;
                };
                let (tx, token, board, rules) = (tx.clone(), token.clone(), board.clone(), rules.clone());
                let spawned = std::thread::Builder::new()
                    .name("regia-agent-local-conn".into())
                    .spawn(move || {
                        let _slot = slot;
                        local::serve_connection_with_rules(
                            LocalStream(stream),
                            &token,
                            &tx,
                            board.as_ref(),
                            &rules,
                        );
                    });
                if let Err(err) = spawned {
                    tracing::warn!(target: "regia_agent", "cannot start local connection thread: {err}");
                }
            }
            Err(err) => {
                tracing::warn!(target: "regia_agent", "local accept on {address} failed: {err}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-7335: macOS `$TMPDIR` is 49 bytes, so a test's agent directory
    /// `$TMPDIR/regia-agent-local-transport-timeout-<pid>-<n>` puts `agent.sock` past macOS's
    /// 104-byte `sun_path` and the bind fails ("path must be shorter than SUN_LEN"). A short path
    /// stays in the agent directory; a long one falls back.
    #[test]
    fn a_socket_path_too_long_for_sun_path_falls_back_to_the_runtime_dir() {
        let short = Path::new("/run/user/1000");
        let near = Path::new("/home/me/game/.regia/agent");
        assert_eq!(
            socket_path(near, dir_key(near), Some(short)),
            Some((near.join(SOCKET_NAME), None)),
            "a short path binds in the agent directory"
        );
        let deep = PathBuf::from(format!("/{}/.regia/agent", "d".repeat(SUN_PATH_MAX)));
        let key = dir_key(&deep);
        let (path, fallback) = socket_path(&deep, key, Some(short)).expect("the fallback fits");
        let fallback = fallback.expect("a fallback directory");
        assert_eq!(fallback, fallback_dir(short, key));
        assert_eq!(path, fallback.join(SOCKET_NAME));
        assert!(fallback.starts_with(short));
        assert!(path.as_os_str().len() < SUN_PATH_MAX);
        assert!(path.to_string_lossy().ends_with("agent.sock"));
        // The same agent directory always gets the same path; another one gets another.
        assert_eq!(
            socket_path(&deep, key, Some(short)),
            Some((path.clone(), Some(fallback)))
        );
        let other = PathBuf::from(format!("/{}/.regia/agent", "e".repeat(SUN_PATH_MAX)));
        assert_ne!(
            socket_path(&other, dir_key(&other), Some(short)).map(|(p, _)| p),
            Some(path)
        );
        // No runtime directory, or one too long itself: nothing fits.
        assert_eq!(socket_path(&deep, key, None), None);
        let long_base = PathBuf::from(format!("/{}", "r".repeat(SUN_PATH_MAX)));
        assert_eq!(socket_path(&deep, key, Some(&long_base)), None);
    }

    /// The boundary: a path of `SUN_PATH_MAX - 1` bytes binds where it is, one byte more falls back.
    #[test]
    fn the_sun_path_boundary_counts_the_terminating_nul() {
        let short = Path::new("/run/user/1000");
        let at = |len: usize| {
            let dir_len = len - SOCKET_NAME.len() - 1;
            PathBuf::from(format!("/{}", "a".repeat(dir_len - 1)))
        };
        let fits = at(SUN_PATH_MAX - 1);
        assert_eq!(fits.join(SOCKET_NAME).as_os_str().len(), SUN_PATH_MAX - 1);
        assert_eq!(socket_path(&fits, 1, Some(short)).and_then(|(_, f)| f), None);
        let over = at(SUN_PATH_MAX);
        assert!(socket_path(&over, 1, Some(short)).and_then(|(_, f)| f).is_some());
    }

    #[test]
    fn the_fallback_needs_a_private_base_directory() {
        let root = regia_test_utils::unique_temp_dir("agent-sock-base");
        let base = root.join("b");
        fs::create_dir_all(&base).expect("base");
        fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).expect("chmod");
        let fallback = base.join("regia-agent-0");
        let err = prepare_fallback(&base, &fallback).expect_err("a shared base is refused");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!fallback.exists(), "nothing is created in a shared base");
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).expect("chmod");
        prepare_fallback(&base, &fallback).expect("a private base takes the fallback");
        let mode = fallback.symlink_metadata().expect("meta").mode();
        assert_eq!(mode & 0o077, 0, "the fallback directory is owner-only");
        let _ = fs::remove_dir_all(&root);
    }

    /// A listener that is alive and accepts nothing must not cost a blocked thread per attempt.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_connect_that_times_out_leaves_no_thread_behind() {
        #![allow(unsafe_code)] // std has no backlog setting.
        use std::os::fd::AsRawFd;

        // SAFETY: the POSIX signature of `listen(2)`.
        unsafe extern "C" {
            fn listen(fd: i32, backlog: i32) -> i32;
        }
        let threads = || {
            fs::read_dir("/proc/self/task")
                .expect("tasks")
                .filter_map(|task| fs::read_to_string(task.ok()?.path().join("comm")).ok())
                .filter(|name| name.trim_end() == CONNECT_THREAD)
                .count()
        };
        let dir = regia_test_utils::unique_temp_dir("agent-full-queue");
        fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("s");
        let listener = UnixListener::bind(&path).expect("bind");
        // SAFETY: the descriptor is open for the call.
        assert_eq!(unsafe { listen(listener.as_raw_fd(), 0) }, 0);
        // The one connection a queue of length 0 takes.
        let waiting = connect_within(&path, Duration::from_secs(5)).expect("room for one");
        assert_eq!(waiting.write_timeout().expect("timeout"), None);
        let timeout = Duration::from_millis(100);
        for _ in 0..4 {
            let start = Instant::now();
            let err = connect_within(&path, timeout).expect_err("the queue is full");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
            assert!(start.elapsed() >= timeout / 2, "it waits for room");
        }
        assert_eq!(threads(), 0, "helper threads still in `connect`");
        // The queue has room again after one accept.
        listener.accept().expect("accept");
        connect_within(&path, Duration::from_secs(5)).expect("room again");
        drop(listener);
        let err = connect_within(&path, timeout).expect_err("nothing listens");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused, "{err}");
        fs::remove_dir_all(dir).expect("cleanup");
    }
}
