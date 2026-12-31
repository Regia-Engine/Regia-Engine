// SPDX-License-Identifier: MPL-2.0
//! Spawn and exec tests (ADR-11031): handles opened the way gilrs-core 0.6 and cpal
//! 0.18 open theirs (an `epoll` and an `eventfd` without close-on-exec, a device file opened
//! `O_RDWR | O_NONBLOCK`, a `pipe()`) reach a plain `Command::spawn` child (the control), and
//! reach neither a child started with `regia_platform::process::spawn` nor the new image after
//! `regia_platform::process::exec_self`.
//!
//! The child is this test binary again (`REGIA_INHERIT_CHILD`): it lists its own descriptors.

#![cfg(unix)]
// The test opens descriptors without close-on-exec, which only raw libc calls can do (ADR-11031).
#![allow(unsafe_code)]

use std::collections::BTreeSet;
use std::ffi::CString;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;

const CHILD: &str = "REGIA_INHERIT_CHILD";
const LEAK_FILE: &str = "REGIA_INHERIT_FILE";

/// One descriptor the child sees: number and link target (empty where the system has none).
fn own_handles() -> Vec<(i32, String)> {
    let dir = if Path::new("/proc/self/fd").is_dir() {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let is_dir = |fd: i32| std::fs::metadata(Path::new(dir).join(fd.to_string())).is_ok_and(|m| m.is_dir());
    // The listing's own directory descriptor is left out here, while it is still open: once closed, its
    // number goes to the next file opened.
    let mut fds: Vec<i32> = std::fs::read_dir(dir)
        .expect("the descriptor list")
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().and_then(|n| n.parse().ok()))
        .filter(|&fd| !is_dir(fd))
        .collect();
    // FreeBSD's `/dev/fd` holds 0, 1 and 2 whatever is open (no `fdescfs` mounted): ask for each low
    // number instead.
    let probe = std::fs::File::open("/dev/null").expect("/dev/null opens");
    if !Path::new(dir).join(probe.as_raw_fd().to_string()).exists() {
        // SAFETY: F_GETFD reads the flags of an integer descriptor; a closed one fails with EBADF.
        fds = (0..1024)
            .filter(|&fd| fd != probe.as_raw_fd() && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0)
            .collect();
    }
    let mut out = Vec::new();
    for fd in fds {
        let target = std::fs::read_link(Path::new(dir).join(fd.to_string()))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.push((fd, target));
    }
    out
}

/// Opens the backend-like handles without close-on-exec; returns their descriptors.
fn open_leaky(file: &Path) -> Vec<i32> {
    let mut fds = Vec::new();
    let mut pipe = [0i32; 2];
    // SAFETY: `pipe` has room for both descriptors (cpal's ALSA wake pipe is made this way).
    assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
    fds.extend(pipe);
    let path = CString::new(file.as_os_str().as_encoded_bytes()).expect("no NUL in a temp path");
    // SAFETY: a valid C path; gilrs-core opens gamepad devices with these flags (no O_CLOEXEC).
    let dev = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
    assert!(dev >= 0, "open {}", file.display());
    fds.push(dev);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // SAFETY: plain syscalls with constant arguments, as gilrs-core's hotplug thread makes
        // them (`EpollCreateFlags::empty()`, `EfdFlags::EFD_NONBLOCK`).
        let (ep, ev) = unsafe { (libc::epoll_create1(0), libc::eventfd(0, libc::EFD_NONBLOCK)) };
        assert!(ep >= 0 && ev >= 0);
        fds.extend([ep, ev]);
    }
    fds
}

fn child(mode: &str, file: &Path) -> Command {
    let mut cmd = Command::new(std::env::current_exe().expect("the test binary path"));
    cmd.args(["--exact", "child_entry", "--nocapture", "--test-threads=1"])
        .env(CHILD, mode)
        .env(LEAK_FILE, file);
    cmd
}

/// The text after `tag` in `line`. libtest prints `test child_entry ... ` before the child's first
/// line of output, so a tag is not always at the start.
fn text_after<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
    line.find(tag).map(|at| &line[at + tag.len()..])
}

/// Parses the child's `handle <fd> <target>` lines.
fn listed(stdout: &str) -> Vec<(i32, String)> {
    stdout
        .lines()
        .filter_map(|l| text_after(l, "handle "))
        .filter_map(|rest| {
            let (fd, target) = rest.split_once(' ').unwrap_or((rest, ""));
            Some((fd.parse().ok()?, target.to_owned()))
        })
        .collect()
}

/// How a leaked handle shows in a child: by link target where the system has them (a reused
/// number then cannot hide or fake a leak), else by number.
fn leaked(parent: &[(i32, String)], child: &[(i32, String)]) -> Vec<(i32, String)> {
    parent
        .iter()
        .filter(|(fd, target)| {
            child.iter().any(|(cfd, ctarget)| {
                if target.is_empty() {
                    cfd == fd
                } else {
                    ctarget == target
                }
            })
        })
        .cloned()
        .collect()
}

#[test]
fn child_entry() {
    let Ok(mode) = std::env::var(CHILD) else { return };
    match mode.as_str() {
        "list" => {
            for (fd, target) in own_handles() {
                println!("handle {fd} {target}");
            }
        }
        "exec" => {
            // A process that re-executes itself: its backends opened handles after start-up.
            regia_platform::process::record_startup_handles().expect("startup handles");
            let file = std::path::PathBuf::from(std::env::var(LEAK_FILE).expect("set by the parent"));
            let fds: BTreeSet<i32> = open_leaky(&file).into_iter().collect();
            for (fd, target) in own_handles().into_iter().filter(|(fd, _)| fds.contains(fd)) {
                println!("opened {fd} {target}");
            }
            let error = regia_platform::process::exec_self(child("list", &file));
            panic!("exec_self returned: {error}");
        }
        other => panic!("unknown child mode {other}"),
    }
}

#[test]
fn spawned_and_exec_images_inherit_no_backend_handle() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let dir = regia_test_utils::unique_temp_dir("inherit-handles");
    let file = dir.join("pad-device");
    std::fs::write(&file, b"x").expect("the stand-in device file");
    regia_platform::process::record_startup_handles().expect("startup handles");
    let fds: BTreeSet<i32> = open_leaky(&file).into_iter().collect();
    let ours: Vec<(i32, String)> = own_handles()
        .into_iter()
        .filter(|(fd, _)| fds.contains(fd))
        .collect();
    assert_eq!(ours.len(), fds.len(), "every opened handle is listed: {ours:?}");

    // Control: a plain spawn passes every one of them on (the leak this request is about).
    let out = child("list", &file).output().expect("the control child");
    assert!(out.status.success(), "{out:?}");
    let control = leaked(&ours, &listed(&String::from_utf8_lossy(&out.stdout)));
    assert_eq!(
        control.len(),
        ours.len(),
        "the control child inherits them: {control:?}"
    );

    // The listing names them as inheritable, not start-up handles.
    let before = regia_platform::process::inheritable_handles().expect("listing");
    for fd in &fds {
        let h = before
            .iter()
            .find(|h| h.fd == *fd)
            .expect("listed as inheritable");
        assert!(!h.at_startup && !h.kept, "{h:?}");
    }

    // The engine's spawn seals first: the child inherits none.
    let sealed = regia_platform::process::spawn(child("list", &file).stdout(std::process::Stdio::piped()))
        .expect("the sealed child")
        .wait_with_output()
        .expect("its output");
    assert!(sealed.status.success(), "{sealed:?}");
    let after = leaked(&ours, &listed(&String::from_utf8_lossy(&sealed.stdout)));
    assert!(after.is_empty(), "inherited after the seal: {after:?}");
    let still = regia_platform::process::inheritable_handles().expect("listing");
    assert!(still.iter().all(|h| !fds.contains(&h.fd)), "{still:?}");

    // A process that re-executes itself: the new image has none of the handles it opened.
    let out = child("exec", &file).output().expect("the exec child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    let opened: Vec<(i32, String)> = stdout
        .lines()
        .filter_map(|l| text_after(l, "opened "))
        .filter_map(|rest| {
            let (fd, target) = rest.split_once(' ').unwrap_or((rest, ""));
            Some((fd.parse().ok()?, target.to_owned()))
        })
        .collect();
    assert_eq!(
        opened.len(),
        fds.len(),
        "the exec child opened its handles: {stdout}"
    );
    let image = listed(&stdout);
    assert!(!image.is_empty(), "the new image listed its handles: {stdout}");
    let through_exec = leaked(&opened, &image);
    assert!(
        through_exec.is_empty(),
        "inherited through exec: {through_exec:?}"
    );

    for fd in fds {
        // SAFETY: descriptors this test opened, closed once.
        unsafe { libc::close(fd) };
    }
    let _ = std::fs::remove_dir_all(&dir);
}
