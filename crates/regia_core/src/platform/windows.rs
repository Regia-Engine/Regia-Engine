// SPDX-License-Identifier: MPL-2.0
//! File opens on Windows, and the process-detach hook through the PE TLS callback table (`.CRT$XLD`).
//!
//! Rust's `std::process::exit` on Windows calls `ExitProcess` directly, skipping the C runtime's
//! `atexit` list and terminating all other threads before `LdrShutdownProcess` runs. A PE TLS
//! callback still runs on the exiting thread with `DLL_PROCESS_DETACH`, giving the session log
//! sink a chance to drain queued records directly to its OS file handle without waiting on the
//! terminated worker thread.

use core::ffi::c_void;
use std::os::windows::io::AsRawHandle as _;
use std::sync::OnceLock;

use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};

/// `DLL_PROCESS_DETACH` notification passed to PE TLS callbacks during `ExitProcess`.
const DLL_PROCESS_DETACH: u32 = 0;

/// Win32 `PIMAGE_TLS_CALLBACK` signature.
type ImageTlsCallback = unsafe extern "system" fn(*mut c_void, u32, *mut c_void);

static PROCESS_DETACH_HOOK: OnceLock<fn()> = OnceLock::new();

/// Invoked by the Windows loader during thread and process lifecycle transitions.
///
/// # Safety
/// Only the Windows loader may invoke this callback through the PE TLS callback table.
/// Panics are caught before returning so control never unwinds into `ntdll`.
#[allow(unsafe_code)]
unsafe extern "system" fn on_tls_callback(_dll_handle: *mut c_void, reason: u32, _reserved: *mut c_void) {
    if reason == DLL_PROCESS_DETACH
        && let Some(&hook) = PROCESS_DETACH_HOOK.get()
    {
        let _ = std::panic::catch_unwind(hook);
    }
}

// SAFETY: `.CRT$XLD` is the read-only linker section merged into the PE `IMAGE_TLS_DIRECTORY`
// callback array on Windows MSVC and GNU targets; `on_tls_callback` matches `PIMAGE_TLS_CALLBACK`
// and never unwinds across the FFI boundary.
#[allow(unsafe_code)]
#[used]
#[unsafe(link_section = ".CRT$XLD")]
static PROCESS_DETACH_TLS_CALLBACK: ImageTlsCallback = on_tls_callback;

/// Registers `hook` to run on `DLL_PROCESS_DETACH` (including `std::process::exit` /
/// `ExitProcess`). Only the first registration takes effect; returns `true` when installed.
///
/// The callback runs after `ExitProcess` has already terminated all other threads and while the
/// loader lock is held: `hook` must not block on other threads, acquire locks that a terminated
/// thread could hold, load DLLs, or allocate on the process heap.
pub(crate) fn register_process_detach(hook: fn()) -> bool {
    // Keep a live reference to both TLS storage and the callback section so the linker retains
    // the PE TLS directory and `.CRT$XLD` entry in every binary that calls `log::init`.
    std::thread_local! {
        static TLS_ANCHOR: core::cell::Cell<u8> = const { core::cell::Cell::new(0) };
    }
    TLS_ANCHOR.with(|cell| cell.set(cell.get()));
    let _ = core::hint::black_box(core::ptr::addr_of!(PROCESS_DETACH_TLS_CALLBACK));
    PROCESS_DETACH_HOOK.set(hook).is_ok()
}

/// Windows has no flag for this; the names that could wait are refused before the open.
pub(crate) fn open_without_waiting(_options: &mut std::fs::OpenOptions) {}

/// The flag that opens a link itself (`FILE_FLAG_OPEN_REPARSE_POINT`) also opens the placeholder of a
/// file that a cloud folder has not downloaded, whose contents then cannot be read. The caller's
/// check before the open is the guard against a link.
pub(crate) fn open_without_waiting_or_link(_options: &mut std::fs::OpenOptions) {}

/// Whether the open file is a disk file, not a console, a pipe or another device.
#[allow(unsafe_code)] // one Win32 query on a handle the caller keeps open; see the SAFETY note
pub(crate) fn is_on_disk(file: &std::fs::File) -> bool {
    // SAFETY: `file` owns an open handle for the length of the call, and `GetFileType` only reads it.
    unsafe { GetFileType(file.as_raw_handle()) == FILE_TYPE_DISK }
}
