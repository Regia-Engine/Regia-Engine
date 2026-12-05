// SPDX-License-Identifier: MPL-2.0
//! Native check of ADR-10907 (a game team's request R51): after an `AppExit`, `App::run` returns
//! with the OS window destroyed, not merely dropped.
//!
//! winit on Windows destroys a dropped window only through a message posted to it. Before
//! ADR-10907 the clean exit dropped the windows in winit's `exiting`, after the event loop's last
//! turn, so that message was never dispatched: a process that went on after `App::run` (a menu that
//! starts the game and waits for it) kept a visible window that Windows reported as not responding.
//!
//! Run it on a Windows desktop: `cargo run -p regia_platform --example exit_destroys_window`. It
//! opens a window, writes `AppExit` on the fifth frame, and after `App::run` returns prints one JSON
//! line `{"is_window":…,"visible":…,"hung":…}` and exits 0 when the window handle is no longer a
//! window, 1 when it still is. Elsewhere it prints `{"skipped":"not windows"}` and exits 0.
// The Win32 window-state queries are FFI (ADR-10907); nothing else here is unsafe.
#![cfg_attr(windows, allow(unsafe_code))]

use std::sync::atomic::{AtomicIsize, Ordering};

use regia_app::prelude::*;
use regia_platform::{PlatformPlugin, WindowHandles, request_clean_exit};

/// The primary window's HWND, kept outside the world (the clean exit drops the world).
static HWND: AtomicIsize = AtomicIsize::new(0);

#[derive(Resource, Default)]
struct Frames(u32);

fn quit_on_fifth_frame(world: &mut World) {
    let frames = {
        let mut frames = world.resource_mut::<Frames>();
        frames.0 += 1;
        frames.0
    };
    if HWND.load(Ordering::Relaxed) == 0
        && let Some(handles) = world.get_resource::<WindowHandles>()
        && let Some((_, window)) = handles.iter().next()
    {
        HWND.store(raw_hwnd(window), Ordering::Relaxed);
    }
    if frames == 5 {
        request_clean_exit(world);
    }
}

#[cfg(windows)]
fn raw_hwnd(window: &winit::window::Window) -> isize {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
        _ => 0,
    }
}

#[cfg(not(windows))]
fn raw_hwnd(_window: &winit::window::Window) -> isize {
    0
}

#[cfg(windows)]
fn report() -> i32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsHungAppWindow, IsWindow, IsWindowVisible};
    let hwnd = HWND.load(Ordering::Relaxed) as windows_sys::Win32::Foundation::HWND;
    if hwnd.is_null() {
        println!("{{\"error\":\"no window handle seen\"}}");
        return 2;
    }
    // SAFETY: the three calls only read the window manager's state for a handle value; a handle
    // that no longer names a window is answered with FALSE.
    let (is_window, visible, hung) = unsafe {
        (
            IsWindow(hwnd) != 0,
            IsWindowVisible(hwnd) != 0,
            IsHungAppWindow(hwnd) != 0,
        )
    };
    println!("{{\"is_window\":{is_window},\"visible\":{visible},\"hung\":{hung}}}");
    i32::from(is_window)
}

#[cfg(not(windows))]
fn report() -> i32 {
    println!("{{\"skipped\":\"not windows\"}}");
    0
}

fn main() {
    let mut app = App::new();
    app.add_plugins(PlatformPlugin)
        .init_resource::<Frames>()
        .add_systems(Update, quit_on_fifth_frame);
    let _ = app.run();
    // A menu process would now wait for its child: the window must already be gone.
    std::process::exit(report());
}
