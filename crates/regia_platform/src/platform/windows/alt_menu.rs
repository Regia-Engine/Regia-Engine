// SPDX-License-Identifier: MPL-2.0
//! Native bare-Alt subclass; also exercised by the standalone Windows seam harness.

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, WM_NCDESTROY};
type Subclass = Option<unsafe extern "system" fn(HWND, u32, usize, isize, usize, usize) -> isize>;
// SAFETY: these declarations match comctl32's documented subclass ABI; callbacks
// live for the process lifetime and only receive live handles from Windows.
#[link(name = "comctl32")]
unsafe extern "system" {
    fn SetWindowSubclass(hwnd: HWND, callback: Subclass, id: usize, data: usize) -> i32;
    fn DefSubclassProc(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> isize;
    fn RemoveWindowSubclass(hwnd: HWND, callback: Subclass, id: usize) -> i32;
}
const ID: usize = 0x5247_414c;

// SAFETY: Windows invokes this static callback with its subclass ABI and live
// HWND on the owning thread; it forwards the exact incoming arguments.
/// # Safety
/// Only Windows may invoke this callback as an installed window subclass.
unsafe extern "system" fn callback(
    hwnd: HWND,
    message: u32,
    wparam: usize,
    lparam: isize,
    id: usize,
    _data: usize,
) -> isize {
    if crate::alt_menu::swallows_message(message, wparam, lparam) {
        return 0;
    }
    if message == WM_NCDESTROY {
        // SAFETY: removes exactly this callback/id on its owning thread.
        unsafe {
            RemoveWindowSubclass(hwnd, Some(callback), id);
        }
    }
    // SAFETY: preserve the subclass chain with the original message arguments.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

/// # Safety
/// `hwnd` must be a live window, retained for the duration of this call.
pub(super) unsafe fn install(hwnd: HWND) -> std::io::Result<()> {
    // SAFETY: reads ownership of the live HWND; optional process output is null.
    let owner = unsafe { GetWindowThreadProcessId(hwnd, std::ptr::null_mut()) };
    // SAFETY: no arguments; identifies the caller without acquiring a handle.
    if owner == 0 || owner != unsafe { GetCurrentThreadId() } {
        return Err(std::io::Error::other(
            "Alt-menu subclass requires the window's owning thread",
        ));
    }
    // SAFETY: thread ownership checked above; static callback, no borrowed data.
    if unsafe { SetWindowSubclass(hwnd, Some(callback), ID, 0) } == 0 {
        return Err(std::io::Error::other("Windows refused the Alt-menu subclass"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, SendMessageW};

    #[repr(C)]
    struct UserObjectFlags {
        f_inherit: i32,
        f_reserved: i32,
        dw_flags: u32,
    }

    const UOI_FLAGS: u32 = 1;
    const WSF_VISIBLE: u32 = 0x0001;
    const DESKTOP_READOBJECTS: u32 = 0x0001;

    // SAFETY: public Kernel32 ABI for querying the current process's session ID.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcessId() -> u32;
        fn ProcessIdToSessionId(process_id: u32, session_id: *mut u32) -> i32;
    }

    // SAFETY: public User32 ABI, used only with windows owned by this test thread and
    // read-only window-station/desktop queries.
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetFocus(hwnd: HWND) -> HWND;
        fn GetFocus() -> HWND;
        fn InvalidateRect(hwnd: HWND, rect: *const RECT, erase: i32) -> i32;
        fn UpdateWindow(hwnd: HWND) -> i32;
        fn GetProcessWindowStation() -> *mut c_void;
        fn GetUserObjectInformationW(
            obj: *mut c_void,
            index: u32,
            info: *mut c_void,
            length: u32,
            length_needed: *mut u32,
        ) -> i32;
        fn OpenInputDesktop(flags: u32, inherit: i32, desired_access: u32) -> *mut c_void;
        fn CloseDesktop(desktop: *mut c_void) -> i32;
    }

    /// Classifies whether the current process has an interactive desktop capable of delivering
    /// `WM_PAINT` to visible windows.
    fn classify_desktop_session(
        session_id: Option<u32>,
        winsta_flags: Option<u32>,
        has_input_desktop: bool,
    ) -> Result<(), String> {
        if session_id == Some(0) {
            return Err("process is in non-interactive Windows session 0 (service or SSH session)".into());
        }
        let Some(flags) = winsta_flags else {
            return Err("process has no queryable window station".into());
        };
        if (flags & WSF_VISIBLE) == 0 {
            return Err(format!(
                "process window station is non-interactive (WSF_VISIBLE unset, flags={flags:#x})"
            ));
        }
        if !has_input_desktop {
            return Err(
                "no active interactive input desktop is accessible (locked workstation or disconnected session)"
                    .into(),
            );
        }
        Ok(())
    }

    /// Queries the live Windows session, window-station visibility (`WSF_VISIBLE`), and active
    /// input desktop to determine whether a visible window can paint.
    fn interactive_desktop_check() -> Result<(), String> {
        let mut session_id = 0u32;
        // SAFETY: `GetCurrentProcessId` takes no pointers; `ProcessIdToSessionId` writes only to
        // our local `session_id` out-parameter.
        let session = unsafe {
            let pid = GetCurrentProcessId();
            (ProcessIdToSessionId(pid, &mut session_id) != 0).then_some(session_id)
        };

        // SAFETY: `GetProcessWindowStation` returns an OS-owned handle that must not be closed;
        // `GetUserObjectInformationW` writes at most `size_of::<UserObjectFlags>()` bytes into
        // `flags` and stores the byte count in `needed`.
        let winsta_flags = unsafe {
            let winsta = GetProcessWindowStation();
            if winsta.is_null() {
                None
            } else {
                let mut flags = UserObjectFlags {
                    f_inherit: 0,
                    f_reserved: 0,
                    dw_flags: 0,
                };
                let mut needed = 0u32;
                let ok = GetUserObjectInformationW(
                    winsta,
                    UOI_FLAGS,
                    std::ptr::from_mut(&mut flags).cast(),
                    size_of::<UserObjectFlags>() as u32,
                    &mut needed,
                );
                (ok != 0).then_some(flags.dw_flags)
            }
        };

        // SAFETY: `OpenInputDesktop` returns either null or a newly opened handle that is closed
        // immediately via `CloseDesktop`.
        let has_input_desktop = unsafe {
            let desk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
            if desk.is_null() {
                false
            } else {
                CloseDesktop(desk);
                true
            }
        };

        classify_desktop_session(session, winsta_flags, has_input_desktop)
    }

    // SAFETY: Windows calls this test observer with a live window and subclass ABI.
    /// # Safety
    /// Called only as a registered subclass on the current test's live window.
    unsafe extern "system" fn observer(
        hwnd: HWND,
        msg: u32,
        wp: usize,
        lp: isize,
        _id: usize,
        data: usize,
    ) -> isize {
        if msg == 0x000f && data != 0 {
            // SAFETY: the paint test retains this counter until after the owned
            // window is destroyed; other tests supply zero, which is not read.
            unsafe { &*(data as *const AtomicUsize) }.fetch_add(1, Ordering::Relaxed);
        }
        if [0x0112, 0x0104, 0x0105, 0x8001].contains(&msg) {
            return 7;
        }
        // SAFETY: preserves the chain for lifecycle messages, including destruction.
        unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
    }

    struct Window(HWND);
    impl Drop for Window {
        fn drop(&mut self) {
            // SAFETY: the test owns this live window on its creating thread.
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }

    #[test]
    fn native_alt_subclass_swallows_bare_alt_and_preserves_the_message_chain() {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: built-in class, valid terminated name, hidden owned window,
        // optional handles/creation data null. This test keeps it until drop.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null());
        let window = Window(hwnd);
        // SAFETY: live test window on this thread, static observer with no data.
        assert_ne!(unsafe { SetWindowSubclass(hwnd, Some(observer), ID + 1, 0) }, 0);
        // SAFETY: live test window on this thread; repeat install is idempotent.
        unsafe {
            install(hwnd).expect("test fixture");
            install(hwnd).expect("test fixture");
        }
        for (msg, wp, lp, result) in [
            (0x0112, 0xf100, 0, 0),
            (0x0112, 0xf10f, 0, 0),
            (0x0112, 0xf100, 0x20, 7),
            (0x0112, 0xf060, 0, 7),
            (0x0112, 0xf020, 0, 7),
            (0x0112, 0xf030, 0, 7),
            (0x0104, 0x12, 0, 7),
            (0x0105, 0x12, 0, 7),
            (0x8001, 0, 0, 7),
        ] {
            // SAFETY: synchronous message to our own window; the observer consumes
            // all non-bare-Alt test messages so no native modal menu can open.
            assert_eq!(unsafe { SendMessageW(hwnd, msg, wp, lp) }, result);
        }
        let address = hwnd as usize;
        let wrong_thread = std::thread::spawn(move || {
            // SAFETY: the owning test retains the HWND until this thread joins;
            // install checks and refuses the wrong thread before any mutation.
            unsafe { install(address as HWND).is_err() }
        })
        .join()
        .expect("test fixture");
        assert!(wrong_thread);
        drop(window);
    }

    #[test]
    fn desktop_session_classifier_detects_non_interactive_environments() {
        assert!(classify_desktop_session(Some(0), Some(WSF_VISIBLE), true).is_err());
        assert!(classify_desktop_session(Some(1), None, true).is_err());
        assert!(classify_desktop_session(Some(1), Some(0), true).is_err());
        assert!(classify_desktop_session(Some(1), Some(WSF_VISIBLE), false).is_err());
        assert_eq!(classify_desktop_session(Some(1), Some(WSF_VISIBLE), true), Ok(()));
    }

    /// Verifies that a visible Win32 window with bare-Alt suppression installed retains keyboard
    /// focus and continues receiving `WM_PAINT` after swallowing `WM_SYSCOMMAND` (`SC_KEYMENU`,
    /// `lparam == 0`).
    ///
    /// Windows does not deliver `WM_PAINT` to visible windows in non-interactive sessions
    /// (Session 0, service/SSH window stations without `WSF_VISIBLE`, or locked/disconnected
    /// desktops), so this test detects a non-interactive environment at run time and prints a
    /// clear skip reason instead of failing spuriously.
    ///
    /// To execute the full interactive assertions on Windows, run from an unlocked desktop
    /// session (for example a local Windows Terminal or PowerShell window, or an interactive
    /// scheduled task in the active console session):
    ///
    /// ```text
    /// cargo test --locked --package=regia_platform --lib native_bare_alt_keeps_focus_and_redraws -- --nocapture
    /// ```
    #[test]
    fn native_bare_alt_keeps_focus_and_redraws() {
        if let Err(reason) = interactive_desktop_check() {
            eprintln!("SKIPPED native_bare_alt_keeps_focus_and_redraws: {reason}");
            return;
        }
        let paints = AtomicUsize::new(0);
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: built-in class, valid strings, a tiny visible window on this
        // thread. Its lifetime ends before the paint counter leaves scope.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                0x1000_0000, // WS_VISIBLE: permit a real update-region paint.
                0,
                0,
                16,
                16,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null());
        let window = Window(hwnd);
        // SAFETY: both subclasses run on this thread; the borrowed counter stays
        // live until the window and its observer are destroyed below.
        unsafe {
            assert_ne!(
                SetWindowSubclass(hwnd, Some(observer), ID + 1, std::ptr::from_ref(&paints) as usize),
                0
            );
            install(hwnd).expect("test fixture");
            SetFocus(hwnd);
            assert_eq!(GetFocus(), hwnd);
        }
        for _ in 0..2 {
            let before = paints.load(Ordering::Relaxed);
            // SAFETY: synchronous calls to our live window. UpdateWindow sends
            // WM_PAINT directly, so this uses no sleep or wall-clock assertion.
            unsafe {
                assert_eq!(SendMessageW(hwnd, 0x0112, 0xf100, 0), 0);
                assert_eq!(GetFocus(), hwnd);
                assert_ne!(InvalidateRect(hwnd, std::ptr::null(), 0), 0);
                assert_ne!(UpdateWindow(hwnd), 0);
            }
            assert!(paints.load(Ordering::Relaxed) > before);
        }
        drop(window);
    }
}
