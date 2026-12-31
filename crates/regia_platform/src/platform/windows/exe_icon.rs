// SPDX-License-Identifier: MPL-2.0
//! The executable's own icon on its windows. A Win32 window shows the icon its class or a
//! `WM_SETICON` gave it, and winit registers its class without one, so a game whose exe carries an
//! icon resource still opens with the generic application icon on the title bar and taskbar.

use windows_sys::Win32::Foundation::{HMODULE, HWND};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_SHARED, LoadImageW, SM_CXICON, SM_CXSMICON,
    SM_CYICON, SM_CYSMICON, SendMessageW, WM_GETICON, WM_SETICON,
};

/// The icon group the resource compiler and `winres`-style build scripts give the application
/// icon, and the one Explorer shows for the exe.
pub(crate) const APP_ICON_ID: u16 = 1;

/// What [`apply_module_icon`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IconOutcome {
    /// The module's icon group is now the window's large and small icon.
    Applied,
    /// The window already had a large icon (set at creation or by the game); left alone.
    AlreadySet,
    /// The module has no icon group with that id: the window keeps the system default.
    NoResource,
}

/// Loads icon group `id` of `module` at the system large and small icon sizes and makes them the
/// icons of `hwnd` (`WM_SETICON`: title bar, taskbar, Alt-Tab) and of its window class
/// (`GCLP_HICON`/`GCLP_HICONSM`, for the process's later windows of that class). `LR_SHARED`
/// leaves the icons owned by the system for the module's lifetime, so nothing is destroyed here.
///
/// # Safety
/// `hwnd` must be a live window owned by the calling thread's process and `module` a loaded module
/// (an executable or a DLL, possibly loaded as a data file) that stays loaded while the window
/// shows the icons.
pub(crate) unsafe fn apply_module_icon(hwnd: HWND, module: HMODULE, id: u16) -> IconOutcome {
    // SAFETY: `hwnd` is live (caller contract); WM_GETICON takes no pointers.
    let current = unsafe { SendMessageW(hwnd, WM_GETICON, ICON_BIG as usize, 0) };
    if current != 0 {
        return IconOutcome::AlreadySet;
    }
    // MAKEINTRESOURCE: the id in the low word of the name pointer.
    let name = usize::from(id) as *const u16;
    let load = |cx, cy| {
        // SAFETY: GetSystemMetrics takes no pointers.
        let (w, h) = unsafe { (GetSystemMetrics(cx), GetSystemMetrics(cy)) };
        // SAFETY: `module` is loaded (caller contract); `name` is an integer resource id, which
        // LoadImageW never dereferences.
        unsafe { LoadImageW(module, name, IMAGE_ICON, w, h, LR_SHARED) }
    };
    let big = load(SM_CXICON, SM_CYICON);
    if big.is_null() {
        return IconOutcome::NoResource;
    }
    let small = load(SM_CXSMICON, SM_CYSMICON);
    let small = if small.is_null() { big } else { small };
    // SAFETY: `hwnd` is live; WM_SETICON takes the icon handle by value.
    unsafe {
        SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big as isize);
        SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
    }
    #[cfg(target_pointer_width = "64")]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GCLP_HICON, GCLP_HICONSM, SetClassLongPtrW};
        // SAFETY: `hwnd` is live and of this process, which owns its class; the class keeps the
        // shared icon handles by value.
        unsafe {
            SetClassLongPtrW(hwnd, GCLP_HICON, big as isize);
            SetClassLongPtrW(hwnd, GCLP_HICONSM, small as isize);
        }
    }
    IconOutcome::Applied
}

/// The running executable's icon group [`APP_ICON_ID`] on `window`, when the exe has one and the
/// window has no icon yet.
#[cfg(has_window)]
pub(crate) fn apply_exe_icon(window: &winit::window::Window) -> IconOutcome {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = window.window_handle() else {
        return IconOutcome::NoResource;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return IconOutcome::NoResource;
    };
    let hwnd = handle.hwnd.get() as HWND;
    // SAFETY: a null name asks for the process's own exe module, which never unloads.
    let exe = unsafe { GetModuleHandleW(std::ptr::null()) };
    if exe.is_null() {
        return IconOutcome::NoResource;
    }
    // SAFETY: `window` keeps `hwnd` alive for this call and is this process's window; the exe
    // module stays loaded for the process's lifetime.
    unsafe { apply_module_icon(hwnd, exe, APP_ICON_ID) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{
        BeginUpdateResourceW, EndUpdateResourceW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        LoadLibraryExW, UpdateResourceW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GCLP_HICON, GetClassLongPtrW, RegisterClassW,
        UnregisterClassW, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// A 32×32, 32-bit icon image as an `RT_ICON` resource holds it: a `BITMAPINFOHEADER` whose
    /// height counts the color and mask rows, the bottom-up BGRA rows, then the 1-bit AND mask.
    fn icon_image() -> Vec<u8> {
        let mut image = Vec::new();
        for field in [40_u32, 32, 64] {
            image.extend_from_slice(&field.to_le_bytes());
        }
        image.extend_from_slice(&1_u16.to_le_bytes()); // planes
        image.extend_from_slice(&32_u16.to_le_bytes()); // bits per pixel
        image.extend_from_slice(&[0; 24]); // compression, size, resolution, palette: none
        for _ in 0..32 * 32 {
            image.extend_from_slice(&[0x30, 0x80, 0xE0, 0xFF]);
        }
        image.extend_from_slice(&[0; 32 * 4]); // AND mask: every pixel opaque
        image
    }

    /// The `RT_GROUP_ICON` directory naming one 32×32 32-bit image, `RT_ICON` id 1.
    fn icon_group(image_len: usize) -> Vec<u8> {
        let mut group = Vec::new();
        for field in [0_u16, 1, 1] {
            group.extend_from_slice(&field.to_le_bytes()); // reserved, type icon, one entry
        }
        group.extend_from_slice(&[32, 32, 0, 0]); // width, height, colors, reserved
        group.extend_from_slice(&1_u16.to_le_bytes()); // planes
        group.extend_from_slice(&32_u16.to_le_bytes()); // bits per pixel
        group.extend_from_slice(&(image_len as u32).to_le_bytes());
        group.extend_from_slice(&1_u16.to_le_bytes()); // RT_ICON id
        group
    }

    /// A copy of the test executable with icon group `id`, loaded as a resource-only module.
    struct IconModule {
        module: HMODULE,
        _dir: regia_test_utils::TempDir,
    }

    impl IconModule {
        fn new(id: u16) -> Self {
            const RT_ICON: usize = 3;
            const RT_GROUP_ICON: usize = 14;
            let dir = regia_test_utils::TempDir::new("exe-icon");
            let path = dir.path().join("with-icon.exe");
            std::fs::copy(std::env::current_exe().expect("test exe path"), &path).expect("copy the test exe");
            let path_w = wide(path.as_os_str());
            let image = icon_image();
            let group = icon_group(image.len());
            // SAFETY: `path_w` is a NUL-terminated path; the resource data outlive the update calls,
            // which copy them, and the handle is closed by EndUpdateResourceW.
            unsafe {
                let update = BeginUpdateResourceW(path_w.as_ptr(), 0);
                assert!(
                    !update.is_null(),
                    "BeginUpdateResourceW: {}",
                    std::io::Error::last_os_error()
                );
                let put = |kind: usize, name: usize, data: &[u8]| {
                    let ok = UpdateResourceW(
                        update,
                        kind as *const u16,
                        name as *const u16,
                        0,
                        data.as_ptr().cast(),
                        data.len() as u32,
                    );
                    assert_ne!(ok, 0, "UpdateResourceW: {}", std::io::Error::last_os_error());
                };
                put(RT_ICON, 1, &image);
                put(RT_GROUP_ICON, usize::from(id), &group);
                assert_ne!(
                    EndUpdateResourceW(update, 0),
                    0,
                    "EndUpdateResourceW: {}",
                    std::io::Error::last_os_error()
                );
            }
            // SAFETY: `path_w` is a NUL-terminated path; a data-file load runs no code.
            let module = unsafe {
                LoadLibraryExW(
                    path_w.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
                )
            };
            assert!(
                !module.is_null(),
                "LoadLibraryExW: {}",
                std::io::Error::last_os_error()
            );
            Self { module, _dir: dir }
        }
    }

    impl Drop for IconModule {
        fn drop(&mut self) {
            // SAFETY: `module` came from LoadLibraryExW and no window shows its icons any more.
            unsafe { FreeLibrary(self.module) };
        }
    }

    /// A hidden top-level window of its own class, destroyed on drop.
    struct TestWindow {
        hwnd: HWND,
        class: Vec<u16>,
        exe: HMODULE,
    }

    impl TestWindow {
        fn new(name: &str) -> Self {
            let class = wide(std::ffi::OsStr::new(&format!(
                "RegiaExeIconTest-{name}-{}",
                std::process::id()
            )));
            // SAFETY: a null name is the process's own exe module.
            let exe = unsafe { GetModuleHandleW(std::ptr::null()) };
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(DefWindowProcW),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: exe,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            // SAFETY: `wc` and its class name outlive the call; the window procedure is the
            // system default.
            let atom = unsafe { RegisterClassW(&wc) };
            assert_ne!(atom, 0, "RegisterClassW: {}", std::io::Error::last_os_error());
            // SAFETY: the class was registered above; no parent, menu or creation data. The window
            // is never shown (no WS_VISIBLE).
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    class.as_ptr(),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    64,
                    64,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    exe,
                    std::ptr::null(),
                )
            };
            assert!(
                !hwnd.is_null(),
                "CreateWindowExW: {}",
                std::io::Error::last_os_error()
            );
            Self { hwnd, class, exe }
        }

        fn icon(&self, which: u32) -> isize {
            // SAFETY: `hwnd` is live until drop; WM_GETICON takes no pointers.
            unsafe { SendMessageW(self.hwnd, WM_GETICON, which as usize, 0) }
        }

        fn class_icon(&self) -> usize {
            // SAFETY: `hwnd` is live until drop.
            unsafe { GetClassLongPtrW(self.hwnd, GCLP_HICON) }
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            // SAFETY: this thread created the window and registered the class.
            unsafe {
                DestroyWindow(self.hwnd);
                UnregisterClassW(self.class.as_ptr(), self.exe);
            }
        }
    }

    /// An exe with icon group 1 gives its window a large and a small icon, on the window and on
    /// the class; a second apply leaves them as they are.
    #[test]
    fn an_exe_icon_resource_becomes_the_window_icon() {
        let module = IconModule::new(APP_ICON_ID);
        let window = TestWindow::new("with");
        assert_eq!(window.icon(ICON_BIG), 0, "a new window has no icon of its own");
        // SAFETY: the window and module live for the whole test.
        let outcome = unsafe { apply_module_icon(window.hwnd, module.module, APP_ICON_ID) };
        assert_eq!(outcome, IconOutcome::Applied);
        assert_ne!(window.icon(ICON_BIG), 0, "WM_GETICON ICON_BIG");
        assert_ne!(window.icon(ICON_SMALL), 0, "WM_GETICON ICON_SMALL");
        assert_ne!(window.class_icon(), 0, "GCLP_HICON");
        // SAFETY: as above.
        let again = unsafe { apply_module_icon(window.hwnd, module.module, APP_ICON_ID) };
        assert_eq!(again, IconOutcome::AlreadySet);
        drop(window);
    }

    /// An exe without the icon group changes nothing: the window keeps no icon of its own.
    ///
    /// The missing group is an id no other test loads. `LR_SHARED` icons stay in the system's
    /// per-process cache after a test module unloads, so asking for `APP_ICON_ID` here could return
    /// the icon of an earlier test's module instead of reporting that this one has none.
    #[test]
    fn an_exe_without_the_icon_leaves_the_window_alone() {
        const MISSING_ID: u16 = APP_ICON_ID + 6;
        let module = IconModule::new(APP_ICON_ID);
        let window = TestWindow::new("without");
        // SAFETY: the window and module live for the whole test.
        let outcome = unsafe { apply_module_icon(window.hwnd, module.module, MISSING_ID) };
        assert_eq!(outcome, IconOutcome::NoResource);
        assert_eq!(window.icon(ICON_BIG), 0);
        assert_eq!(window.icon(ICON_SMALL), 0);
        assert_eq!(window.class_icon(), 0);
        drop(window);
    }
}
