// SPDX-License-Identifier: MPL-2.0
//! iOS services: the Simulator bring-up's minimal seam (spec 140 § 3.2, ADR-10443).
//!
//! **Bring-up stubs.** Only what `hello_window` needs to start on the iOS Simulator is real here
//! (`exit_immediately`, `process_alive`, `os_info` through `sysctlbyname`). The UIKit-backed items
//! of spec 140 § 3.2 (`open_url` through `UIApplication`, `NSLocale` languages, `UIDevice` version)
//! are stubs that report "unknown" or `unsupported`; the platform-seam change replaces them.

use crate::services::parse::locale_from_env;
use crate::services::{OsInfo, ServiceError};

/// Stub: `UIApplication.openURL` is not wired up yet (spec 140 § 3.2).
pub(crate) fn open_url(_url: &str) -> Result<(), ServiceError> {
    Err(ServiceError::Unsupported(
        "open_url on iOS (bring-up stub, spec 140 § 3.2)",
    ))
}

/// Stub: the POSIX locale variables only (a UIKit launch usually has none); `NSLocale` comes with
/// the platform-seam change.
pub(crate) fn system_locale() -> Option<String> {
    locale_from_env(|var| regia_core::brand::env_var(var).ok())
}

/// A `sysctlbyname` string value (`hw.machine` is the model identifier, e.g. `iPhone18,2`; the
/// Simulator reports the Mac's `arm64`).
fn sysctl_string(name: &std::ffi::CStr) -> Option<String> {
    let mut buf = [0u8; 256];
    let mut len = buf.len();
    // SAFETY: `name` is NUL-terminated, `buf` is writable for `len` bytes and `len` is updated
    // with the number written; no new value is set (null, 0).
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let bytes = buf.get(..len)?;
    let text = String::from_utf8_lossy(bytes)
        .trim_end_matches('\0')
        .trim()
        .to_owned();
    (!text.is_empty()).then_some(text)
}

/// A `sysctlbyname` 64-bit integer value (`hw.memsize`).
fn sysctl_u64(name: &std::ffi::CStr) -> Option<u64> {
    let mut value: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `value` is writable for `len` bytes; no new value is set.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of::<u64>()).then_some(value)
}

/// The model identifier and RAM from `sysctl`; the version string is a stub (`UIDevice` comes with
/// the platform-seam change).
pub(crate) fn os_info() -> OsInfo {
    let mut info = OsInfo::unknown();
    info.version = "iOS".to_owned();
    info.device_model = sysctl_string(c"hw.machine").unwrap_or_default();
    info.total_ram_bytes = sysctl_u64(c"hw.memsize").unwrap_or(0);
    info
}

/// Ends the process now with `code`, without running exit handlers (dev and test builds only; a
/// shipping iOS game never quits itself, spec 140 § 4).
pub(crate) fn exit_immediately(code: i32) -> ! {
    // SAFETY: `_exit` takes no pointers and never returns.
    unsafe { libc::_exit(code) }
}

/// iOS runs one instance of an app: no single-instance lock file (spec 140 § 3.2).
pub(crate) fn instance_lock_dir() -> Option<(std::path::PathBuf, String)> {
    None
}

/// Whether process `pid` is alive (`kill(pid, 0)`; EPERM: alive under another user).
pub(crate) fn process_alive(pid: u32) -> Option<bool> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    // SAFETY: signal 0 only checks that the pid exists; no signal is sent.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Some(true);
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Some(false),
        Some(libc::EPERM) => Some(true),
        _ => None,
    }
}

/// iOS runs one instance of an app: there is never another window to raise.
pub(crate) fn raise_instance_window(_pid: u32) -> bool {
    false
}

// libSystem's notify(3) API (`<notify.h>`): the thermal pressure level is published as the state of
// the `kOSThermalNotificationPressureLevelName` notification (`<libkern/OSThermalNotification.h>`).
// SAFETY: the declarations match `<notify.h>`; each call site states its own contract.
unsafe extern "C" {
    fn notify_register_check(name: *const std::ffi::c_char, out_token: *mut std::ffi::c_int) -> u32;
    fn notify_get_state(token: std::ffi::c_int, state: *mut u64) -> u32;
}

/// `kOSThermalNotificationPressureLevelName`.
const THERMAL_PRESSURE_NOTIFICATION: &std::ffi::CStr = c"com.apple.system.thermalpressurelevel";

/// A device reports iOS's scale (steps of ten); the Simulator relays its Mac host's macOS scale.
fn pressure_status(level: u64) -> crate::services::ThermalStatus {
    if cfg!(target_abi = "sim") {
        crate::services::ThermalStatus::from_macos_pressure_level(level)
    } else {
        crate::services::ThermalStatus::from_ios_pressure_level(level)
    }
}

/// The system thermal pressure level as a [`crate::services::ThermalState`] (no headroom: iOS
/// gives no forecast); `None` when the notification cannot be read. Registered once per process.
pub(crate) fn thermal_state() -> Option<crate::services::ThermalState> {
    static TOKEN: std::sync::OnceLock<Option<std::ffi::c_int>> = std::sync::OnceLock::new();
    let token = (*TOKEN.get_or_init(|| {
        let mut token: std::ffi::c_int = 0;
        // SAFETY: the name is NUL-terminated and `token` is writable; the call only registers.
        let status = unsafe { notify_register_check(THERMAL_PRESSURE_NOTIFICATION.as_ptr(), &raw mut token) };
        (status == 0).then_some(token)
    }))?;
    let mut level: u64 = 0;
    // SAFETY: `token` came from a successful `notify_register_check`; `level` is writable.
    if unsafe { notify_get_state(token, &raw mut level) } != 0 {
        return None;
    }
    Some(crate::services::ThermalState {
        status: pressure_status(level),
        headroom: None,
    })
}

/// Hides `window` now (the fast exit, ADR-8833).
#[cfg(has_window)]
pub(crate) fn hide_window_now(window: &winit::window::Window) -> &'static str {
    window.set_visible(false);
    "ios: hidden"
}

// The Objective-C runtime and libdispatch (both in every iOS process; UIKit links them).
// SAFETY: the declarations match `<objc/runtime.h>` and `<objc/message.h>`; `objc_msgSend` is only
// called after a transmute to the exact signature of the message sent.
#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn sel_registerName(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn objc_msgSend();
}

// SAFETY: the declarations match `<dispatch/queue.h>` (the main queue is the exported
// `_dispatch_main_q` object that `dispatch_get_main_queue()` returns).
unsafe extern "C" {
    /// The main queue object (`dispatch_get_main_queue()` is a macro for its address).
    static _dispatch_main_q: u8;
    fn dispatch_async_f(
        queue: *const std::ffi::c_void,
        context: *mut std::ffi::c_void,
        work: extern "C" fn(*mut std::ffi::c_void),
    );
}

/// `UIApplication.sharedApplication.idleTimerDisabled = on` (Android's `FLAG_KEEP_SCREEN_ON`),
/// posted to the main queue because UIKit is main-thread only (ADR-10786).
pub(crate) fn set_keep_screen_on(on: bool) {
    /// Runs on the main queue; a non-null context means "on".
    extern "C" fn apply(context: *mut std::ffi::c_void) {
        let on = !context.is_null();
        type Getter =
            unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        type SetBool = unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, bool);
        // SAFETY: the class and selector names are NUL-terminated; `objc_msgSend` is called through
        // the exact signatures of `+[UIApplication sharedApplication]` (returns an object) and
        // `-[UIApplication setIdleTimerDisabled:]` (takes a `BOOL`, which is C `bool` on arm64),
        // on the main thread, and only with a non-null receiver.
        unsafe {
            let class = objc_getClass(c"UIApplication".as_ptr());
            if class.is_null() {
                return;
            }
            let get = std::mem::transmute::<unsafe extern "C" fn(), Getter>(objc_msgSend);
            let app = get(class, sel_registerName(c"sharedApplication".as_ptr()));
            if app.is_null() {
                return;
            }
            let set = std::mem::transmute::<unsafe extern "C" fn(), SetBool>(objc_msgSend);
            set(app, sel_registerName(c"setIdleTimerDisabled:".as_ptr()), on);
        }
    }
    let context = if on {
        std::ptr::without_provenance_mut(1)
    } else {
        std::ptr::null_mut()
    };
    // SAFETY: `_dispatch_main_q` is the process's main queue, which lives forever; `apply` takes
    // only the context pointer's nullness and never dereferences it.
    unsafe { dispatch_async_f((&raw const _dispatch_main_q).cast(), context, apply) };
    tracing::info!(target: "regia_platform", "keep screen on: {on} (UIApplication.idleTimerDisabled)");
}

/// The display link that asks a ProMotion panel for its full rate (ADR-10913); window builds only.
#[cfg(has_window)]
mod display_link {
    use super::super::display_rate::{FrameRateRange, frame_rate_range};
    use super::{_dispatch_main_q, dispatch_async_f, objc_getClass, objc_msgSend, sel_registerName};

    // The display link that sets the panel rate (ADR-10913). UIKit runs its update cycle, and with it
    // winit's `drawRect:` (the `RedrawRequested` event), at 60 Hz on a ProMotion panel unless an
    // active `CADisplayLink` or animation asks for more: `CADisableMinimumFrameDurationOnPhone` in the
    // Info.plist only allows rates above 60. A display link with a do-nothing target whose
    // `preferredFrameRateRange` names the rate is that request.
    // SAFETY: the declarations match `<objc/runtime.h>`; each call site states its contract.
    #[link(name = "objc", kind = "dylib")]
    unsafe extern "C" {
        fn objc_allocateClassPair(
            superclass: *mut std::ffi::c_void,
            name: *const std::ffi::c_char,
            extra_bytes: usize,
        ) -> *mut std::ffi::c_void;
        fn objc_registerClassPair(class: *mut std::ffi::c_void);
        fn class_addMethod(
            class: *mut std::ffi::c_void,
            name: *mut std::ffi::c_void,
            imp: unsafe extern "C" fn(),
            types: *const std::ffi::c_char,
        ) -> bool;
    }

    // SAFETY: `NSRunLoopCommonModes` is an `NSString *const` exported by Foundation
    // (`<Foundation/NSRunLoop.h>`), only read.
    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        /// `NSRunLoopCommonModes`: the display link keeps firing during scrolls and touches.
        static NSRunLoopCommonModes: *mut std::ffi::c_void;
    }

    /// The display link, created on the main queue by the first request and kept for the process.
    static DISPLAY_LINK: std::sync::atomic::AtomicPtr<std::ffi::c_void> =
        std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

    /// The display link's action: nothing; its existence sets the rate.
    ///
    /// # Safety
    /// Called only by the Objective-C runtime as the `regiaTick:` method (`v@:@`); it reads none
    /// of its arguments.
    unsafe extern "C" fn display_link_tick(
        _this: *mut std::ffi::c_void,
        _cmd: *mut std::ffi::c_void,
        _link: *mut std::ffi::c_void,
    ) {
    }

    /// Creates the display link and adds it to the main run loop; null when a class is missing.
    ///
    /// # Safety
    /// Main thread only (UIKit and the main run loop).
    unsafe fn create_display_link() -> *mut std::ffi::c_void {
        type Send0 =
            unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        type Send2 = unsafe extern "C" fn(
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
            *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
        // SAFETY: (the whole body) every class and selector name is NUL-terminated; `objc_msgSend` is
        // called through the exact signatures of `+new`, `-retain` and `+mainRunLoop` (no arguments,
        // returns an object), `+displayLinkWithTarget:selector:` (object, selector; returns an object)
        // and `-addToRunLoop:forMode:` (two objects; returns void, the ignored return register is
        // harmless), on the main thread, with non-null receivers only. The registered class adds one
        // method of type `v@:@`, matching `display_link_tick`.
        unsafe {
            let base = objc_getClass(c"NSObject".as_ptr());
            let link_class = objc_getClass(c"CADisplayLink".as_ptr());
            let run_loop_class = objc_getClass(c"NSRunLoop".as_ptr());
            if base.is_null() || link_class.is_null() || run_loop_class.is_null() {
                return std::ptr::null_mut();
            }
            let tick = sel_registerName(c"regiaTick:".as_ptr());
            let mut target_class = objc_getClass(c"RegiaDisplayLinkTarget".as_ptr());
            if target_class.is_null() {
                target_class = objc_allocateClassPair(base, c"RegiaDisplayLinkTarget".as_ptr(), 0);
                if target_class.is_null() {
                    return std::ptr::null_mut();
                }
                let imp = std::mem::transmute::<
                    unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, *mut std::ffi::c_void),
                    unsafe extern "C" fn(),
                >(display_link_tick);
                class_addMethod(target_class, tick, imp, c"v@:@".as_ptr());
                objc_registerClassPair(target_class);
            }
            let send0 = std::mem::transmute::<unsafe extern "C" fn(), Send0>(objc_msgSend);
            let send2 = std::mem::transmute::<unsafe extern "C" fn(), Send2>(objc_msgSend);
            // The target lives for the process (the link retains it too).
            let target = send0(target_class, sel_registerName(c"new".as_ptr()));
            if target.is_null() {
                return std::ptr::null_mut();
            }
            let link = send2(
                link_class,
                sel_registerName(c"displayLinkWithTarget:selector:".as_ptr()),
                target,
                tick,
            );
            if link.is_null() {
                return std::ptr::null_mut();
            }
            // Kept for the process: the run loop holds it too, but the pointer outlives any pool.
            send0(link, sel_registerName(c"retain".as_ptr()));
            let run_loop = send0(run_loop_class, sel_registerName(c"mainRunLoop".as_ptr()));
            if run_loop.is_null() {
                return std::ptr::null_mut();
            }
            send2(
                link,
                sel_registerName(c"addToRunLoop:forMode:".as_ptr()),
                run_loop,
                NSRunLoopCommonModes,
            );
            link
        }
    }

    /// `UIScreen.mainScreen.maximumFramesPerSecond`: 120 on a ProMotion panel, 60 on others.
    ///
    /// # Safety
    /// Main thread only (UIKit).
    unsafe fn panel_max_fps() -> f32 {
        type Send0 =
            unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        type SendInt = unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> isize;
        // SAFETY: `+[UIScreen mainScreen]` returns an object, `-maximumFramesPerSecond` an
        // `NSInteger`; called on the main thread with non-null receivers.
        unsafe {
            let class = objc_getClass(c"UIScreen".as_ptr());
            if class.is_null() {
                return 60.0;
            }
            let send0 = std::mem::transmute::<unsafe extern "C" fn(), Send0>(objc_msgSend);
            let screen = send0(class, sel_registerName(c"mainScreen".as_ptr()));
            if screen.is_null() {
                return 60.0;
            }
            let get = std::mem::transmute::<unsafe extern "C" fn(), SendInt>(objc_msgSend);
            let fps = get(screen, sel_registerName(c"maximumFramesPerSecond".as_ptr()));
            if fps > 0 { fps as f32 } else { 60.0 }
        }
    }

    /// Asks the panel for `fps` (the frame pacer's hint) or, for `0`, its full rate (ADR-10913):
    /// the display link's `preferredFrameRateRange`, set on the main queue. The window is not needed
    /// on iOS (one screen); the argument keeps the seam's signature.
    pub(crate) fn set_frame_rate_hint(_window: &winit::window::Window, fps: f32) {
        /// Runs on the main queue; the context carries the rate's bits shifted left, low bit set.
        extern "C" fn apply(context: *mut std::ffi::c_void) {
            let bits = u32::try_from(context.addr() >> 1).unwrap_or(0);
            let fps = f32::from_bits(bits);
            type SetRange =
                unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, FrameRateRange);
            type Responds = unsafe extern "C" fn(
                *mut std::ffi::c_void,
                *mut std::ffi::c_void,
                *mut std::ffi::c_void,
            ) -> bool;
            // SAFETY: on the main thread (the main queue); `create_display_link` and `panel_max_fps`
            // need nothing else. `-respondsToSelector:` takes a selector and returns a `BOOL` (C
            // `bool` on arm64); `-setPreferredFrameRateRange:` takes a `CAFrameRateRange` by value,
            // which `FrameRateRange` matches field for field.
            unsafe {
                let mut link = DISPLAY_LINK.load(std::sync::atomic::Ordering::Acquire);
                if link.is_null() {
                    link = create_display_link();
                    if link.is_null() {
                        tracing::warn!(target: "regia_platform", "display link: not created (the panel stays at its default rate)");
                        return;
                    }
                    DISPLAY_LINK.store(link, std::sync::atomic::Ordering::Release);
                }
                let panel = panel_max_fps();
                let range = frame_rate_range(fps, panel);
                let set_sel = sel_registerName(c"setPreferredFrameRateRange:".as_ptr());
                let responds = std::mem::transmute::<unsafe extern "C" fn(), Responds>(objc_msgSend);
                if !responds(link, sel_registerName(c"respondsToSelector:".as_ptr()), set_sel) {
                    return;
                }
                let set = std::mem::transmute::<unsafe extern "C" fn(), SetRange>(objc_msgSend);
                set(link, set_sel, range);
                tracing::info!(
                    target: "regia_platform",
                    "display link: preferred {:.0} Hz, range {:.0}-{:.0} (panel {panel:.0} Hz)",
                    range.preferred,
                    range.minimum,
                    range.maximum
                );
            }
        }
        let bits = if fps.is_finite() && fps > 0.0 {
            fps.to_bits()
        } else {
            0
        };
        let context = std::ptr::without_provenance_mut((usize::try_from(bits).unwrap_or(0) << 1) | 1);
        // SAFETY: `_dispatch_main_q` is the process's main queue, which lives forever; `apply` reads
        // only the context pointer's address and never dereferences it.
        unsafe { dispatch_async_f((&raw const _dispatch_main_q).cast(), context, apply) };
    }
}
#[cfg(has_window)]
pub(crate) use display_link::set_frame_rate_hint;
