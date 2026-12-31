// SPDX-License-Identifier: MPL-2.0
//! Target-specific foundation services.

#[cfg(unix)]
mod unix;
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) mod web;
#[cfg(target_os = "windows")]
pub(crate) mod windows;

/// The board's product name from the firmware tables (DMI), as Linux publishes it. `None` on every
/// other target, on a board without the table, and where it cannot be read.
///
/// Here and not behind the `regia_platform` seam because `regia_app` picks its schedule executor
/// from it before any plugin runs, and `regia_platform` is built on `regia_app`.
pub fn board_product_name() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/sys/devices/virtual/dmi/id/product_name").ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(unix)]
pub(crate) use unix::{is_on_disk, open_without_waiting, open_without_waiting_or_link};
#[cfg(windows)]
pub(crate) use windows::{is_on_disk, open_without_waiting, open_without_waiting_or_link};

/// A browser has no FIFO or device to wait for.
#[cfg(not(any(unix, windows)))]
pub(crate) fn open_without_waiting(_options: &mut std::fs::OpenOptions) {}

/// A browser has no FIFO, device or link.
#[cfg(not(any(unix, windows)))]
pub(crate) fn open_without_waiting_or_link(_options: &mut std::fs::OpenOptions) {}

/// Nothing but a file can be open here.
#[cfg(not(any(unix, windows)))]
pub(crate) fn is_on_disk(_file: &std::fs::File) -> bool {
    true
}

/// Runs `hook` when the C runtime's `exit` runs. On Linux, Android, macOS and iOS that is both a
/// return from `main` and `std::process::exit` (std's exit goes through libc `exit`), while the
/// process's other threads still run. `false` if it could not be registered.
///
/// **Windows:** only a return from `main` (and the C runtime's own `exit`) reaches `atexit`;
/// Rust's `std::process::exit` calls `ExitProcess` directly, which skips `atexit` and is covered
/// separately by [`windows::register_process_detach`].
///
/// `hook` must not unwind: every caller catches panics inside it.
#[cfg(not(target_arch = "wasm32"))]
#[allow(unsafe_code)] // one libc call that stores a plain function pointer; see the SAFETY note
pub(crate) fn at_exit(hook: extern "C" fn()) -> bool {
    // SAFETY: `atexit` stores a plain function pointer with no captured state; `hook` does not
    // unwind (see above).
    unsafe { libc::atexit(hook) == 0 }
}

/// No process exit to hook in a browser: the page's lifetime ends the module.
#[cfg(target_arch = "wasm32")]
pub(crate) fn at_exit(_hook: extern "C" fn()) -> bool {
    false
}
