// SPDX-License-Identifier: MPL-2.0
//! The OS accessibility settings on Windows (ADR-16831): high contrast and client-area animation
//! from `SystemParametersInfoW`, the text size from the user's accessibility registry key.
//!
//! A hidden top-level window on its own thread gets the `WM_SETTINGCHANGE` broadcasts, which a
//! message-only window would not. A slow timer covers a change that is not broadcast.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer, MSG,
    PostThreadMessageW, RegisterClassW, SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST, SetTimer,
    SystemParametersInfoW, WM_QUIT, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use winit::window::Window;

use super::wide;
use crate::os_accessibility::{Mailbox, OsAccessibilitySettings};

/// The timer that re-reads whether or not Windows announced a change.
const SLOW_TIMER: usize = 1;
const SLOW_MS: u32 = 5000;
/// The timer a broadcast starts, stopped when it fires: a theme switch sends many in a row.
const SETTLE_TIMER: usize = 2;
const SETTLE_MS: u32 = 50;

#[derive(Default)]
struct Shared {
    mailbox: Mailbox,
    stop: AtomicBool,
    /// The watcher thread's id once its message queue exists, else 0.
    thread: AtomicU32,
}

/// The watcher behind `crate::OsAccessibilityWatcher`.
pub(crate) struct AccessibilityWatch {
    shared: Arc<Shared>,
}

impl AccessibilityWatch {
    pub(crate) fn start(_window: &Window, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let shared = Arc::new(Shared::default());
        let thread_shared = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("regia-os-a11y".into())
            .spawn(move || watch(&thread_shared, &*wake));
        if let Err(err) = spawned {
            tracing::warn!(target: "regia_platform", "OS accessibility settings are not followed: {err}");
        }
        Self { shared }
    }

    pub(crate) fn poll(&mut self) -> Option<OsAccessibilitySettings> {
        self.shared.mailbox.take()
    }
}

impl Drop for AccessibilityWatch {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        let thread = self.shared.thread.load(Ordering::Acquire);
        if thread != 0 {
            // SAFETY: posts a plain message by thread id; an id that is gone makes the call fail.
            unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) };
        }
    }
}

/// The hidden window's procedure: a settings change (re)starts the settle timer.
///
/// # Safety
/// Only the system calls it, as the `lpfnWndProc` of the class [`watch`] registers, on the thread that
/// owns `hwnd`.
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_SETTINGCHANGE {
        // A broadcast is sent, not posted: `GetMessageW` runs this procedure without returning, so
        // a timer message carries the news to the loop. Setting it again restarts it.
        // SAFETY: `hwnd` is this thread's own live window.
        unsafe { SetTimer(hwnd, SETTLE_TIMER, SETTLE_MS, None) };
        return 0;
    }
    // SAFETY: forwards the arguments the system called this procedure with.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn watch(shared: &Shared, wake: &(dyn Fn() + Send + Sync)) {
    let publish = || {
        if shared.mailbox.put(read()) {
            wake();
        }
    };
    publish();
    let class = wide("RegiaOsAccessibility");
    let title = wide("");
    // SAFETY: a null name asks for this executable's module handle.
    let module = unsafe { GetModuleHandleW(std::ptr::null()) };
    let desc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(window_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: module,
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class.as_ptr(),
    };
    // SAFETY: `desc` and the class name it points to outlive the call. A second watcher finds the
    // class already registered, which the window creation below accepts.
    unsafe { RegisterClassW(&desc) };
    // SAFETY: the class and title are NUL-terminated and outlive the call; no parent, menu or
    // creation parameter. The window is never shown.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            module,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        tracing::warn!(
            target: "regia_platform",
            "OS accessibility settings are read once only: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    // SAFETY: `hwnd` is the window created above, owned by this thread.
    unsafe { SetTimer(hwnd, SLOW_TIMER, SLOW_MS, None) };
    // SAFETY: takes no arguments and cannot fail.
    shared
        .thread
        .store(unsafe { GetCurrentThreadId() }, Ordering::Release);

    // SAFETY: MSG is plain data; all-zero is a valid value.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while !shared.stop.load(Ordering::Acquire) {
        // SAFETY: `msg` is writable; the call blocks until this thread has a message.
        if unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } <= 0 {
            break;
        }
        if msg.message == WM_TIMER && msg.hwnd == hwnd {
            if msg.wParam == SETTLE_TIMER {
                // SAFETY: `hwnd` is this thread's own live window.
                unsafe { KillTimer(hwnd, SETTLE_TIMER) };
            }
            publish();
            continue;
        }
        // SAFETY: `msg` was filled by `GetMessageW`.
        unsafe { DispatchMessageW(&msg) };
    }
    shared.thread.store(0, Ordering::Release);
    // SAFETY: destroys this thread's own window, and its timers with it.
    unsafe { DestroyWindow(hwnd) };
}

fn read() -> OsAccessibilitySettings {
    OsAccessibilitySettings {
        high_contrast: high_contrast(),
        text_scale: text_scale(),
        reduced_motion: client_area_animation().map(|on| !on),
    }
    .sanitized()
}

fn high_contrast() -> Option<bool> {
    let mut info = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        dwFlags: 0,
        lpszDefaultScheme: std::ptr::null_mut(),
    };
    // SAFETY: `info` is a writable HIGHCONTRASTW with `cbSize` set, as this action requires. The
    // scheme pointer it returns is not read.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            std::ptr::from_mut(&mut info).cast(),
            0,
        )
    };
    (ok != 0).then_some(info.dwFlags & HCF_HIGHCONTRASTON != 0)
}

fn client_area_animation() -> Option<bool> {
    let mut on = 0i32;
    // SAFETY: this action writes one BOOL (4 bytes) to `on`.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            std::ptr::from_mut(&mut on).cast(),
            0,
        )
    };
    (ok != 0).then_some(on != 0)
}

/// The Settings app's text size, a percentage. Windows writes the value only once the user moved
/// the slider, and does not document it, so anything unexpected reads as "not reported".
fn text_scale() -> Option<f32> {
    let key = wide("Software\\Microsoft\\Accessibility");
    let value = wide("TextScaleFactor");
    let mut percent = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: the names are NUL-terminated UTF-16; `percent` is writable for `size` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            std::ptr::from_mut(&mut percent).cast(),
            &mut size,
        )
    };
    (status == 0).then_some(percent).and_then(scale_of_percent)
}

/// The slider runs from 100 % to 225 %.
fn scale_of_percent(percent: u32) -> Option<f32> {
    (100..=225).contains(&percent).then_some(percent as f32 / 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_size_is_a_percentage_in_the_sliders_range() {
        assert_eq!(scale_of_percent(150), Some(1.5));
        assert_eq!(scale_of_percent(0), None);
        assert_eq!(scale_of_percent(400), None);
    }

    #[test]
    fn windows_reports_contrast_and_animation() {
        let settings = read();
        assert!(settings.high_contrast.is_some() && settings.reduced_motion.is_some());
    }

    #[test]
    fn the_watcher_thread_reads_and_stops() {
        let shared = Arc::new(Shared::default());
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::spawn(move || watch(&thread_shared, &|| {}));
        while shared.thread.load(Ordering::Acquire) == 0 && !thread.is_finished() {
            std::thread::yield_now();
        }
        assert!(shared.mailbox.take().is_some());
        drop(AccessibilityWatch { shared });
        thread.join().unwrap();
    }
}
