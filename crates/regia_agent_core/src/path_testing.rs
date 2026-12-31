// SPDX-License-Identifier: MPL-2.0
//! Shared by the path-confinement tests of this crate.

use std::path::{Path, PathBuf};
use std::time::Duration;

use regia_ecs::prelude::World;

use crate::protocol::RpcError;

/// An existing regular file that lies under neither the temp directory (an allowed root) nor a
/// temp project. Appending a name to it gives a path nothing can be created at.
#[doc(hidden)]
pub fn outside_file() -> PathBuf {
    let temp = std::env::temp_dir();
    let temp = temp.canonicalize().unwrap_or(temp);
    [
        concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
        "/etc/hosts",
        "/etc/passwd",
        "C:\\Windows\\win.ini",
    ]
    .into_iter()
    .filter_map(|path| Path::new(path).canonicalize().ok())
    .find(|path| path.is_file() && !path.starts_with(&temp))
    // invariant: test helper (feature `test-support`), never in a shipped build.
    .expect("a file outside the temp directory")
}

/// A world whose project is `root`.
#[doc(hidden)]
pub fn project_world(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::settings::AgentSettings {
        project_dir: Some(root.to_path_buf()),
    });
    world
}

/// `data.reason` of an error.
#[doc(hidden)]
pub fn reason(error: &RpcError) -> &str {
    error
        .data
        .as_ref()
        .and_then(|data| data["reason"].as_str())
        .unwrap_or_default()
}

/// `data.code` of an error.
#[doc(hidden)]
pub fn code(error: &RpcError) -> &str {
    error
        .data
        .as_ref()
        .and_then(|data| data["code"].as_str())
        .unwrap_or_default()
}

/// Makes a FIFO at `path`.
#[cfg(unix)]
#[doc(hidden)]
pub fn fifo(path: &Path) {
    let made = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        // invariant: test helper (feature `test-support`), never in a shipped build.
        .expect("mkfifo runs");
    assert!(made.success(), "mkfifo {}", path.display());
}

/// Creates a file of `len` zero bytes that takes no disk space.
#[doc(hidden)]
pub fn sparse(path: &Path, len: u64) {
    // invariant: test helper (feature `test-support`), never in a shipped build.
    let file = std::fs::File::create(path).expect("create");
    // invariant: test helper (feature `test-support`), never in a shipped build.
    file.set_len(len).expect("set_len");
}

/// What `call` answers, or a panic when it is still running after a while: a read of a FIFO
/// nobody writes never returns.
#[cfg(unix)]
#[doc(hidden)]
pub fn answers<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(call());
    });
    rx.recv_timeout(Duration::from_secs(20))
        // invariant: test helper (feature `test-support`), never in a shipped build.
        .expect("the call blocked")
}
