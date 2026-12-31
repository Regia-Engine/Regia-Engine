// SPDX-License-Identifier: MPL-2.0
//! Linux services, and the part of them FreeBSD shares (ADR-15360): the X11 and Wayland desktop,
//! `xdg-open`, the XDG runtime directory and the POSIX calls. What Linux reads from procfs or
//! sysfs, or asks of a Linux-only call, has its FreeBSD counterpart in `freebsd.rs`; the items
//! here that stay Linux-only say so in their `cfg`.

use std::process::Stdio;

use crate::services::ServiceError;
use crate::services::parse::locale_from_env;
#[cfg(target_os = "linux")]
use crate::services::{
    OsInfo,
    parse::{meminfo_total_bytes, os_release_value},
};

/// Hands the URL to `xdg-open` and returns without waiting for the browser.
pub(crate) fn open_url(url: &str) -> Result<(), ServiceError> {
    let mut child = regia_core::program::command("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ServiceError::Os {
            operation: "open_url (xdg-open)",
            message: e.to_string(),
        })?;
    // Reap the child in the background so it doesn't linger as a zombie.
    let spawned = std::thread::Builder::new()
        .name("regia-xdg-open".into())
        .spawn(move || match child.wait() {
            Ok(status) if !status.success() => {
                tracing::warn!(target: "regia_platform", "xdg-open exited with {status}");
            }
            Err(err) => tracing::warn!(target: "regia_platform", "xdg-open: {err}"),
            Ok(_) => {}
        });
    if let Err(err) = spawned {
        tracing::debug!(target: "regia_platform", "cannot spawn xdg-open reaper thread: {err}");
    }
    Ok(())
}

/// What a borderless window gets on `monitor` (ADR-20134). X11, Xwayland included: the CRTC's
/// rectangle in physical pixels. Wayland: the logical size times the scale the compositor will
/// prefer, which winit's integer output scale does not give.
#[cfg(has_window)]
pub(crate) fn fullscreen_extent(
    monitor: &winit::monitor::MonitorHandle,
    fractional: bool,
) -> crate::window::MonitorExtent {
    use winit::platform::wayland::MonitorHandleExtWayland as _;
    let size: (u32, u32) = monitor.size().into();
    let scale = monitor.scale_factor();
    match monitor.logical_size() {
        Some(logical) => crate::wayland_fullscreen_extent(size, Some(logical), scale, fractional),
        None => crate::window::MonitorExtent {
            physical_size: size,
            scale_factor: scale,
        },
    }
}

/// Whether the compositor draws windows at fractional scales (Wayland only).
#[cfg(has_window)]
pub(crate) fn fractional_scaling(event_loop: &winit::event_loop::ActiveEventLoop) -> bool {
    use winit::platform::wayland::ActiveEventLoopExtWayland as _;
    event_loop.has_fractional_scaling()
}

/// `LC_ALL`, then `LC_MESSAGES`, then `LANG`.
pub(crate) fn system_locale() -> Option<String> {
    locale_from_env(|var| regia_core::brand::env_var(var).ok())
}

#[cfg(target_os = "linux")]
fn read_trimmed(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// The machine's name from its firmware's maker and product strings: the product alone when it
/// already starts with the maker, and empty when the firmware gives neither.
pub(crate) fn device_model(vendor: Option<String>, product: Option<String>) -> String {
    match (vendor, product) {
        (Some(v), Some(p)) if !p.starts_with(&v) => format!("{v} {p}"),
        (_, Some(p)) => p,
        (Some(v), None) => v,
        (None, None) => String::new(),
    }
}

/// `/etc/os-release`, `/proc/meminfo` and the DMI product name.
#[cfg(target_os = "linux")]
pub(crate) fn os_info() -> OsInfo {
    let mut info = OsInfo::unknown();
    let os_release = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .unwrap_or_default();
    let distro = os_release_value(&os_release, "PRETTY_NAME")
        .or_else(|| os_release_value(&os_release, "NAME"))
        .unwrap_or_else(|| "Linux".to_owned());
    info.version = match read_trimmed("/proc/sys/kernel/osrelease") {
        Some(kernel) => format!("{distro} (kernel {kernel})"),
        None => distro,
    };
    info.device_model = device_model(
        read_trimmed("/sys/devices/virtual/dmi/id/sys_vendor"),
        read_trimmed("/sys/devices/virtual/dmi/id/product_name"),
    );
    info.total_ram_bytes = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| meminfo_total_bytes(&m))
        .unwrap_or(0);
    info
}

/// Sets the Wayland `app_id` and the X11 `WM_CLASS` (class and instance) to `app_id`.
#[cfg(has_window)]
pub(crate) fn with_app_id(
    attrs: winit::window::WindowAttributes,
    app_id: &str,
) -> winit::window::WindowAttributes {
    use winit::platform::wayland::WindowAttributesExtWayland;
    use winit::platform::x11::WindowAttributesExtX11;
    let attrs = WindowAttributesExtWayland::with_name(attrs, app_id, app_id);
    WindowAttributesExtX11::with_name(attrs, app_id, app_id)
}

/// Ends the process now with `code`, without running exit handlers (the clean exit's watchdog).
pub(crate) fn exit_immediately(code: i32) -> ! {
    // SAFETY: `_exit` takes no pointers and never returns; skipping the exit handlers (where a
    // stuck GPU driver blocks) is the point.
    unsafe { libc::_exit(code) }
}

/// The screen-reader bridge's AT-SPI adapter (`accesskit` feature, ADR-1998): AccessKit's Unix adapter
/// talks to the accessibility bus over D-Bus from its own thread, so it needs no window handle.
#[cfg(all(feature = "accesskit-adapters", target_os = "linux"))]
pub(crate) mod accesskit_adapter {
    use crate::accessibility::{AccessKitBridge, BridgeHandler, OsAccessKitAdapter};

    /// The adapter's name in the agent's report.
    pub(crate) const NAME: &str = "atspi";
    /// AT-SPI does not need the window hidden while the adapter attaches.
    pub(crate) const CREATE_HIDDEN: bool = false;

    struct AtSpi(accesskit_unix::Adapter);

    impl OsAccessKitAdapter for AtSpi {
        fn update(&mut self, factory: Box<dyn FnOnce() -> accesskit::TreeUpdate + '_>) {
            self.0.update_if_active(factory);
        }

        fn set_window_focused(&mut self, focused: bool) {
            self.0.update_window_focus_state(focused);
        }
    }

    /// The AT-SPI adapter; it activates when the session's screen reader is enabled.
    pub(crate) fn create(
        _window: &winit::window::Window,
        bridge: &AccessKitBridge,
    ) -> Result<Box<dyn OsAccessKitAdapter>, String> {
        let handler = BridgeHandler::new(bridge.clone());
        Ok(Box::new(AtSpi(accesskit_unix::Adapter::new(
            handler.clone(),
            handler.clone(),
            handler,
        ))))
    }
}

/// The per-user directory of the single-instance lock (ADR-8833) and a file-name prefix:
/// `$XDG_RUNTIME_DIR` (per user, mode 0700), else the temp dir with the uid in the name.
pub(crate) fn instance_lock_dir() -> Option<(std::path::PathBuf, String)> {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => Some((std::path::PathBuf::from(dir), String::new())),
        None => Some((std::env::temp_dir(), format!("regia-{}-", user_id()))),
    }
}

fn user_id() -> u32 {
    // SAFETY: getuid takes no arguments and cannot fail.
    unsafe { libc::getuid() }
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

/// Raising another process's window needs the compositor's say on Wayland and X11 (focus
/// stealing prevention): nothing to do.
pub(crate) fn raise_instance_window(_pid: u32) -> bool {
    false
}

/// Takes `window` off screen now (the fast exit, ADR-8833): X11 `XUnmapWindow` through winit;
/// Wayland has no hide in winit, so a null buffer is attached and committed (xdg-shell unmaps the
/// toplevel) and the display flushed.
#[cfg(has_window)]
pub(crate) fn hide_window_now(window: &winit::window::Window) -> &'static str {
    use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    let display = window.display_handle().map(|h| h.as_raw());
    let surface = window.window_handle().map(|h| h.as_raw());
    match (display, surface) {
        (Ok(RawDisplayHandle::Wayland(d)), Ok(RawWindowHandle::Wayland(s))) => {
            match wayland_unmap(d.display.as_ptr(), s.surface.as_ptr()) {
                Ok(()) => "wayland: null buffer committed",
                Err(err) => {
                    tracing::warn!(target: "regia_platform", "regia fast exit: wayland unmap failed: {err}");
                    "wayland: unmap failed"
                }
            }
        }
        _ => {
            window.set_visible(false);
            "x11: unmapped"
        }
    }
}

/// Attaches a null buffer to `surface` and commits, then flushes `display`, through the
/// libwayland-client winit already loaded. Adapted from the absorbed fast-quit source
/// (docs/ported-sources.toml); requests per the Wayland core protocol (`wl_surface.attach`
/// opcode 1, `wl_surface.commit` opcode 6). The library has the same name and interface on
/// FreeBSD.
#[cfg(has_window)]
fn wayland_unmap(display: *mut std::ffi::c_void, surface: *mut std::ffi::c_void) -> Result<(), String> {
    use std::ffi::c_void;
    /// `union wl_argument` (8 bytes).
    #[repr(C)]
    #[derive(Clone, Copy)]
    union WlArgument {
        i: i32,
        o: *mut c_void,
        _wide: u64,
    }
    type MarshalArrayFlags =
        unsafe extern "C" fn(*mut c_void, u32, *const c_void, u32, u32, *mut WlArgument) -> *mut c_void;
    type GetVersion = unsafe extern "C" fn(*mut c_void) -> u32;
    type DisplayFlush = unsafe extern "C" fn(*mut c_void) -> i32;
    const WL_SURFACE_ATTACH: u32 = 1;
    const WL_SURFACE_COMMIT: u32 = 6;
    if display.is_null() || surface.is_null() {
        return Err("no display or surface".into());
    }
    // SAFETY: the pointers are winit's live wl_display and wl_surface proxies (the caller holds
    // the window); RTLD_NOLOAD only finds the copy winit already loaded; the symbols are
    // libwayland-client's public API with these C signatures, and libwayland serialises
    // requests on the display internally.
    unsafe {
        let lib = libc::dlopen(
            c"libwayland-client.so.0".as_ptr(),
            libc::RTLD_NOW | libc::RTLD_NOLOAD,
        );
        if lib.is_null() {
            return Err("libwayland-client.so.0 not loaded".into());
        }
        let marshal = libc::dlsym(lib, c"wl_proxy_marshal_array_flags".as_ptr());
        let version = libc::dlsym(lib, c"wl_proxy_get_version".as_ptr());
        let flush = libc::dlsym(lib, c"wl_display_flush".as_ptr());
        if marshal.is_null() || version.is_null() || flush.is_null() {
            return Err("libwayland-client has no wl_proxy_marshal_array_flags".into());
        }
        let marshal: MarshalArrayFlags = std::mem::transmute::<*mut c_void, MarshalArrayFlags>(marshal);
        let version: GetVersion = std::mem::transmute::<*mut c_void, GetVersion>(version);
        let flush: DisplayFlush = std::mem::transmute::<*mut c_void, DisplayFlush>(flush);
        let v = version(surface);
        let mut attach = [
            WlArgument {
                o: std::ptr::null_mut(),
            },
            WlArgument { i: 0 },
            WlArgument { i: 0 },
        ];
        marshal(
            surface,
            WL_SURFACE_ATTACH,
            std::ptr::null(),
            v,
            0,
            attach.as_mut_ptr(),
        );
        marshal(
            surface,
            WL_SURFACE_COMMIT,
            std::ptr::null(),
            v,
            0,
            std::ptr::null_mut(),
        );
        if flush(display) < 0 {
            return Err(format!("wl_display_flush: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// Identifies whether `window` is connected over X11/Xwayland or Wayland (ADR-11565).
#[cfg(has_window)]
pub(crate) fn cursor_grab_backend(window: &winit::window::Window) -> crate::cursor_grab::CursorGrabBackend {
    use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    match window.display_handle().map(|handle| handle.as_raw()) {
        Ok(RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_)) => {
            crate::cursor_grab::CursorGrabBackend::X11
        }
        Ok(RawDisplayHandle::Wayland(_)) => crate::cursor_grab::CursorGrabBackend::Wayland,
        _ => crate::cursor_grab::CursorGrabBackend::Other,
    }
}

/// Applies `requested` cursor grab on Linux/desktop Unix (ADR-11565): X11/Xwayland applies
/// `Locked` as `Confined`; Wayland tries `Locked` and steps to `Confined` only on `NotSupported`.
#[cfg(has_window)]
pub(crate) fn apply_cursor_grab(
    window: &winit::window::Window,
    requested: crate::CursorGrab,
) -> Result<crate::cursor_grab::CursorGrabApplied, crate::cursor_grab::CursorGrabError> {
    let backend = cursor_grab_backend(window);
    crate::cursor_grab::apply_winit_cursor_grab(window, requested, backend)
}

/// Releases whole free glibc arena pages after a stage's resource destructors (ADR-11304).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)] // ADR-11304: documented MT-Safe libc allocator reclamation, no pointers.
pub(crate) fn reclaim_stage_memory() {
    let _span = tracing::debug_span!("reclaim_stage_memory").entered();
    // SAFETY: malloc_trim is MT-Safe and accepts a padding size, with no pointer or ownership
    // preconditions. It releases only free pages from glibc's arenas, never live allocations.
    let released = unsafe { libc::malloc_trim(0) } != 0;
    tracing::debug!(target: "regia_platform", released, "reclaimed free stage heap pages");
}

/// Pins glibc's trim and mmap thresholds for a stage runner (ADR-11415): `true` when both
/// `mallopt` calls were accepted.
#[cfg(all(has_window, target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)] // ADR-11415: documented MT-Safe mallopt calls with integer arguments only.
pub(crate) fn pin_stage_allocator(policy: crate::stages::StageAllocatorPolicy) -> bool {
    let (Ok(trim), Ok(mmap)) = (
        libc::c_int::try_from(policy.trim_threshold),
        libc::c_int::try_from(policy.mmap_threshold),
    ) else {
        return false;
    };
    // SAFETY: mallopt is MT-Safe and takes two integers; it only changes glibc's thresholds
    // for later frees and allocations and never touches a live allocation.
    let trimmed = unsafe { libc::mallopt(libc::M_TRIM_THRESHOLD, trim) } == 1;
    // SAFETY: as above.
    let mapped = unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, mmap) } == 1;
    trimmed && mapped
}

#[cfg(target_os = "linux")]
mod cgroup;
#[cfg(target_os = "linux")]
pub(crate) use cgroup::process_memory_limit_bytes;

/// Applies the configured Linux window policy before the event loop is built.
#[cfg(all(has_window, target_os = "linux"))]
pub(crate) fn apply_window_backend<T>(builder: &mut winit::event_loop::EventLoopBuilder<T>) {
    use winit::platform::x11::EventLoopBuilderExtX11;
    if crate::window_backend::xwayland_preferred() {
        builder.with_x11();
    }
}

// Fixed-code virtual keyboard for isolated physical play proofs (ADR-12145). Linux only: its key
// numbers are Linux evdev codes and its descriptor passing is written against Linux's `msghdr`.
#[cfg(target_os = "linux")]
pub(crate) mod virtual_keyboard;
#[cfg(target_os = "linux")]
pub use virtual_keyboard::WaylandPhysicalKeyboard;

// Wayland file drops through a data device of the window's own connection (ADR-14937).
#[cfg(all(target_os = "linux", has_window))]
mod wayland_drop;
#[cfg(all(target_os = "linux", has_window))]
pub(crate) use wayland_drop::{WaylandDropWorker, start_wayland_drop};

// Native Linux OS color-scheme feed over XDG Desktop Portal Settings (D-Bus).
#[cfg(all(target_os = "linux", any(has_window, test)))]
mod theme_portal;
#[cfg(all(test, has_window, target_os = "linux"))]
pub(crate) use theme_portal::set_session_bus_override;
#[cfg(all(target_os = "linux", has_window))]
pub(crate) use theme_portal::{
    query_system_dark_appearance as system_dark_appearance, start_linux_theme_feed,
};

/// Where Linux and the BSDs keep ICC profiles: `icc` in the user's data folder, `color/icc` in each
/// `XDG_DATA_DIRS` folder, colord's store, and the older `~/.color/icc`.
pub(crate) fn icc_profile_dirs() -> Vec<std::path::PathBuf> {
    let shared = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
    icc_profile_dirs_from(dirs::data_dir(), dirs::home_dir(), &shared)
}

fn icc_profile_dirs_from(
    data: Option<std::path::PathBuf>,
    home: Option<std::path::PathBuf>,
    shared: &str,
) -> Vec<std::path::PathBuf> {
    // The base directory spec's default, read even when the variable leaves it out.
    let defaults = ["/usr/local/share", "/usr/share"];
    let shared = shared.split(':').filter(|d| d.starts_with('/')).chain(defaults);
    let mut out: Vec<std::path::PathBuf> = data.map(|d| d.join("icc")).into_iter().collect();
    out.extend(home.map(|h| h.join(".color/icc")));
    out.extend(shared.map(|d| std::path::Path::new(d).join("color/icc")));
    out.push("/var/lib/color/icc".into());
    let mut seen = std::collections::HashSet::new();
    out.retain(|d| seen.insert(d.clone()));
    out
}

#[cfg(test)]
mod icc_tests {
    /// User folders come first, each folder once, and a relative entry is ignored as the base
    /// directory spec asks.
    #[test]
    fn icc_folders_follow_the_base_directories() {
        let dirs = super::icc_profile_dirs_from(
            Some("/home/a/.local/share".into()),
            Some("/home/a".into()),
            "/opt/share:relative:/usr/share",
        );
        let dirs: Vec<_> = dirs.iter().filter_map(|d| d.to_str()).collect();
        assert_eq!(
            dirs,
            [
                "/home/a/.local/share/icc",
                "/home/a/.color/icc",
                "/opt/share/color/icc",
                "/usr/share/color/icc",
                "/usr/local/share/color/icc",
                "/var/lib/color/icc",
            ]
        );
    }
}
