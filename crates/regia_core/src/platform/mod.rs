// SPDX-License-Identifier: MPL-2.0
//! Target-specific foundation services.

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) mod web;

/// Runs `hook` when the C runtime's `exit` runs. On Linux, Android, macOS and iOS that is both a
/// return from `main` and `std::process::exit` (std's exit goes through libc `exit`), while the
/// process's other threads still run. `false` if it could not be registered.
///
/// **Windows:** only a return from `main` (and the C runtime's own `exit`) reaches it; Rust's
/// `std::process::exit` calls `ExitProcess` directly, which skips the C runtime's `atexit` list,
/// so a Windows host ending with `process::exit` calls [`crate::log::flush`] first.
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
