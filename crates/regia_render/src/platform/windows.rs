// SPDX-License-Identifier: MPL-2.0
//! Windows: the exit hook through the C runtime's `atexit`, the loaded-`dxcompiler.dll` lookup (ADR-10121),
//! the sky worker's background priority (ADR-10866).

/// Lowers the sky worker to background mode (`THREAD_MODE_BACKGROUND_BEGIN`: low CPU, IO and
/// memory priority) through [`regia_platform::background::lower_current_thread_priority`], as the
/// pak verify and pipeline warm workers already are; Linux lowers it to nice 19 (ADR-10866).
/// `false` if the OS refused.
pub(crate) fn lower_current_thread_priority() -> bool {
    regia_platform::background::lower_current_thread_priority()
}

/// Not available here: the boot timeline counts from the renderer plugin's build instead.
pub(crate) fn process_age() -> Option<std::time::Duration> {
    None
}

/// Runs `hook` when `main` returns or the C runtime's `exit` runs (`atexit`), before the exit
/// handlers registered earlier (a loaded GPU driver's, run in reverse order). `false` if it could
/// not be registered.
///
/// **Not reached by `std::process::exit` on Windows:** Rust's `process::exit` calls `ExitProcess`
/// directly, which skips the C runtime's `atexit` list (unlike Linux, where it goes through libc
/// `exit`). A host that ends with `process::exit` calls `PipelineWarmQueue::shutdown` first.
///
/// A process ended with `TerminateProcess` or by a crash never runs it; neither does it need to:
/// the OS reclaims the workers with the process.
#[allow(unsafe_code)]
pub(crate) fn at_exit(hook: extern "C" fn()) -> bool {
    // SAFETY: `atexit` stores a plain function pointer; `hook` must not unwind, which every
    // caller guarantees by catching panics inside it.
    unsafe { libc::atexit(hook) == 0 }
}

/// Whether the renderer keeps its first Vulkan instance until the process ends (ADR-5794):
/// `false` here: no driver reload failure has been measured on Windows (the limit found on Linux
/// is glibc's static TLS surplus).
pub(crate) fn keeps_vulkan_drivers_loaded() -> bool {
    false
}

/// No Metal device on this platform (ADR-5860): the allocator report is the only GPU figure.
pub(crate) fn device_allocated_bytes(_device: &wgpu::Device) -> Option<u64> {
    None
}

// SAFETY: the declaration matches the Win32 `GetModuleHandleW` signature (kernel32, `LPCWSTR` in,
// `HMODULE` out); `kernel32` is linked into every Windows process.
#[allow(unsafe_code)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(module_name: *const u16) -> *mut core::ffi::c_void;
}

/// Whether this process has `dxcompiler.dll` loaded (ADR-10121). wgpu's DX12 backend loads it
/// (`Dx12Compiler::Auto`, from the executable's folder or `PATH`) when it creates the instance and
/// holds it while the instance and its devices live; when it is not found, FXC compiles instead.
/// `GetModuleHandleW` only looks up a module already loaded: it loads nothing and takes no
/// reference.
#[allow(unsafe_code)]
pub(crate) fn dynamic_dxc_loaded() -> bool {
    let name: Vec<u16> = "dxcompiler.dll"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the call; the returned
    // handle is only compared with null, never used or freed.
    !unsafe { GetModuleHandleW(name.as_ptr()) }.is_null()
}

/// Not macOS: no `SystemVersion.plist` (ADR-8896).
pub(crate) fn macos_system_version_plist() -> Option<String> {
    None
}

/// Copies an opaque, top-down DIB into the window's client area and flushes the GDI batch.
#[allow(unsafe_code)]
pub(crate) fn present_native_splash(
    window: &regia_platform::OsWindow,
    frame: &crate::boot::native::Frame,
) -> crate::boot::native::PresentResult<()> {
    use wgpu::rwh::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GdiFlush, GetDC, ReleaseDC, SetDIBitsToDevice,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    let handle = window.window_handle()?;
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return Err("missing Win32 window handle".into());
    };
    let hwnd = raw.hwnd.get() as windows_sys::Win32::Foundation::HWND;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: frame.width as i32,
            biHeight: -(frame.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: the handle borrows the live primary window on its owning thread. The header
    // describes exactly the initialized top-down BGRA words; neither pointer is retained.
    // ReleaseDC balances GetDC on both successful and unsuccessful transfers.
    unsafe {
        if IsWindowVisible(hwnd) == 0 {
            return Err("Win32 window is hidden".into());
        }
        let dc = GetDC(hwnd);
        if dc.is_null() {
            return Err("Win32 window has no device context".into());
        }
        let lines = SetDIBitsToDevice(
            dc,
            0,
            0,
            frame.width,
            frame.height,
            0,
            0,
            0,
            frame.height,
            frame.pixels.as_ptr().cast(),
            &info,
            DIB_RGB_COLORS,
        );
        let flushed = GdiFlush();
        ReleaseDC(hwnd, dc);
        if lines != frame.height as i32 || flushed == 0 {
            return Err("GDI declined the splash bitmap".into());
        }
    }
    Ok(())
}
