// SPDX-License-Identifier: MPL-2.0

//! A no-op `liblog` for the qemu determinism leg (`legs.sh build qemu`).
//!
//! The qemu leg links every test executable statically (`+crt-static`), so qemu-aarch64 user mode
//! needs no bionic sysroot. The NDK ships `liblog` as a shared library only, and `android_log-sys`
//! links `-llog`, so a suite whose tests reach `regia_core` (it logs through `android_logger` on
//! Android) cannot link. A qemu run has no logcat to write to: these definitions accept every call
//! and drop the message. `legs.sh` builds this file with `rustc --emit obj` for
//! `aarch64-linux-android` and archives it as `liblog.a` in a directory only the qemu build
//! searches. Device legs (Android) link the real `liblog`.
//!
//! The variadic C entry points (`__android_log_print`, `__android_log_assert`) are defined with
//! their fixed parameters only: on AArch64 Linux a variadic call passes the fixed arguments the
//! same way, and these bodies read none of them.

#![no_std]

use core::ffi::{c_char, c_int, c_void};

unsafe extern "C" {
    fn abort() -> !;
}

/// `__android_log_write(prio, tag, text)`: drops the message.
#[unsafe(no_mangle)]
pub extern "C" fn __android_log_write(_prio: c_int, _tag: *const c_char, _text: *const c_char) -> c_int {
    0
}

/// `__android_log_buf_write(buf, prio, tag, text)`: drops the message.
#[unsafe(no_mangle)]
pub extern "C" fn __android_log_buf_write(
    _buf: c_int,
    _prio: c_int,
    _tag: *const c_char,
    _text: *const c_char,
) -> c_int {
    0
}

/// `__android_log_print(prio, tag, fmt, ...)`: drops the message.
#[unsafe(no_mangle)]
pub extern "C" fn __android_log_print(_prio: c_int, _tag: *const c_char, _fmt: *const c_char) -> c_int {
    0
}

/// `__android_log_vprint(prio, tag, fmt, ap)`: drops the message.
#[unsafe(no_mangle)]
pub extern "C" fn __android_log_vprint(
    _prio: c_int,
    _tag: *const c_char,
    _fmt: *const c_char,
    _ap: *mut c_void,
) -> c_int {
    0
}

/// `__android_log_assert(cond, tag, fmt, ...)`: the real one logs and aborts; this one aborts.
#[unsafe(no_mangle)]
pub extern "C" fn __android_log_assert(_cond: *const c_char, _tag: *const c_char, _fmt: *const c_char) -> ! {
    // SAFETY: `abort` is bionic's, linked from the static libc; it takes no arguments and never
    // returns.
    unsafe { abort() }
}

/// `__android_log_is_loggable(prio, tag, default)`: nothing is loggable, so callers skip the write.
#[unsafe(no_mangle)]
pub extern "C" fn __android_log_is_loggable(_prio: c_int, _tag: *const c_char, _default: c_int) -> c_int {
    0
}

/// `__android_log_is_loggable_len(prio, tag, len, default)`: nothing is loggable.
#[unsafe(no_mangle)]
pub extern "C" fn __android_log_is_loggable_len(
    _prio: c_int,
    _tag: *const c_char,
    _len: usize,
    _default: c_int,
) -> c_int {
    0
}

/// `__android_log_write_log_message(message)`: drops the message.
#[unsafe(no_mangle)]
pub extern "C" fn __android_log_write_log_message(_message: *mut c_void) {}
