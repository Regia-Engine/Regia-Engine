// SPDX-License-Identifier: MPL-2.0
//! `window.get`, `window.set`, `vfs.mounts`, `vfs.exists`, `vfs.list`, `vfs.read` and
//! `vfs.mount_pak`: the primary window and the virtual file system (spec 11 §§ 1 and 4, ADR-7232,
//! book/agents/window-and-vfs.md).
//!
//! `window.set` changes the primary window's `Window` component; the platform layer applies it to
//! the OS window in `PostUpdate`, so `window.get` right after the call returns the requested values
//! and the physical size follows a frame later. The `vfs.*` methods read through the `Vfs` resource
//! with validated `mount://` paths, so they reach exactly what the game itself can read.

use regia_app::prelude::*;
use regia_platform::{
    CursorGrab, CursorGrabState, CursorRelease, ExtraWindowRefused, MobileScreen, MobileScreenApplied,
    MonitorSelector, MountPoint, PresentMode, PrimaryWindow, RenderFramesSkipped, ScreenOrientation, Vfs,
    VfsError, VfsPath, Window, WindowHandles, WindowMode, WindowOcclusion, WindowStatus,
};
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

/// Largest `vfs.read` answer (`max_bytes` is clamped to it).
pub const VFS_READ_MAX_BYTES: u64 = 1 << 20;

/// `vfs.read`'s `max_bytes` when omitted.
pub const VFS_READ_DEFAULT_BYTES: u64 = 64 * 1024;

/// Largest logical window edge `window.set` accepts.
const MAX_WINDOW_EDGE: f64 = 16_384.0;

fn mode_name(mode: WindowMode) -> &'static str {
    mode.name()
}

fn present_name(mode: PresentMode) -> &'static str {
    match mode {
        PresentMode::Vsync => "vsync",
        PresentMode::VsyncRelaxed => "vsync_relaxed",
        PresentMode::Immediate => "immediate",
    }
}

fn grab_name(grab: CursorGrab) -> &'static str {
    grab.name()
}

fn unknown_value(param: &str, value: &str, allowed: &str) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        "window_value_unknown",
        format!("`{param}` {value:?} is not one of {allowed}"),
        format!("pass one of {allowed}"),
    )
}

fn primary_window(world: &mut World) -> Result<Entity, RpcError> {
    let mut q = world.query_filtered::<Entity, (With<PrimaryWindow>, With<Window>)>();
    q.iter(world).next().ok_or_else(|| {
        RpcError::new(
            protocol::UNSUPPORTED,
            "window_none",
            "there is no primary window (a headless or server run)",
            "window.* needs a windowed run; vfs.* works headless",
        )
    })
}

/// `window.get`'s `monitor`: `null` when unset, else `{ kind, name?, index? }`.
fn monitor_selector_json(selector: Option<&MonitorSelector>) -> Value {
    match selector {
        None => Value::Null,
        Some(MonitorSelector::ByName(name)) => json!({ "kind": "name", "name": name }),
        Some(MonitorSelector::ByIndex(index)) => json!({ "kind": "index", "index": index }),
        Some(other) => json!({ "kind": other.kind() }),
    }
}

/// `window.set`'s `monitor`: `"current"`, `"primary"`, `{ "name": string }` or
/// `{ "index": integer }`.
fn monitor_selector_param(params: &Value) -> Result<Option<MonitorSelector>, RpcError> {
    const ALLOWED: &str = "\"current\", \"primary\", { name } or { index }";
    let bad = |what: &str| unknown_value("monitor", what, ALLOWED);
    match params.get("monitor") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(kind)) => match kind.as_str() {
            "current" => Ok(Some(MonitorSelector::Current)),
            "primary" => Ok(Some(MonitorSelector::Primary)),
            other => Err(bad(other)),
        },
        Some(Value::Object(fields)) if fields.len() == 1 => {
            if let Some(name) = fields.get("name") {
                match name.as_str() {
                    Some(name) if !name.is_empty() && name.len() <= 4096 => {
                        Ok(Some(MonitorSelector::ByName(name.to_owned())))
                    }
                    _ => Err(bad(&name.to_string())),
                }
            } else if let Some(index) = fields.get("index") {
                index
                    .as_u64()
                    .and_then(|i| u32::try_from(i).ok())
                    .map(|i| Some(MonitorSelector::ByIndex(i)))
                    .ok_or_else(|| bad(&index.to_string()))
            } else {
                Err(bad(&Value::Object(fields.clone()).to_string()))
            }
        }
        Some(other) => Err(bad(&other.to_string())),
    }
}

/// Whether the OS last reported `entity` hidden from view; false without a report.
fn os_occluded(world: &World, entity: Entity) -> bool {
    world.get::<WindowOcclusion>(entity).is_some_and(|o| o.occluded)
}

/// Frames this window skipped acquire and present; `0` when the counter component is absent.
fn frames_skipped(world: &World, entity: Entity) -> u64 {
    world
        .get::<RenderFramesSkipped>(entity)
        .map(|skipped| skipped.frames)
        .unwrap_or(0)
}

fn window_json(
    w: &Window,
    status: Option<&WindowStatus>,
    grab: Option<&CursorGrabState>,
    release: Option<&CursorRelease>,
    occluded: bool,
    skipped: u64,
) -> Value {
    let effective = grab.map(|g| g.effective.name());
    let backend = grab.map(|g| g.backend.name());
    let fallback = grab.and_then(|g| g.fallback);
    let error = grab.and_then(|g| g.error.as_ref()).map(|e| {
        json!({
            "code": e.code(),
            "requested": e.requested.name(),
            "attempted": e.attempted.name(),
            "backend": e.backend.name(),
            "message": e.message,
        })
    });
    let held = grab
        .map(|g| g.held_by_release)
        .unwrap_or_else(|| release.is_some_and(|r| r.0));
    json!({
        "title": w.title,
        "width": w.logical_size.0,
        "height": w.logical_size.1,
        "mode": mode_name(w.mode),
        "monitor": monitor_selector_json(w.monitor.as_ref()),
        "fullscreen_monitor": status.and_then(|s| s.fullscreen_monitor),
        "fullscreen_monitor_name": status.and_then(|s| s.fullscreen_monitor_name.clone()),
        "present_mode": present_name(w.present_mode),
        "resizable": w.resizable,
        "decorations": w.decorations,
        "cursor_visible": w.cursor_visible,
        "cursor_grab": grab_name(w.cursor_grab),
        "cursor_grab_effective": effective,
        "cursor_grab_backend": backend,
        "cursor_grab_fallback": fallback,
        "cursor_grab_error": error,
        "cursor_grab_held": held,
        "cursor_image": w.cursor_image.as_ref().map(|image| {
            json!({
                "width": image.size().0,
                "height": image.size().1,
                "hotspot_x": image.hotspot().0,
                "hotspot_y": image.hotspot().1,
            })
        }),
        "ime_enabled": w.ime_enabled,
        "app_id": w.app_id,
        "physical_width": w.physical_size.0,
        "physical_height": w.physical_size.1,
        "scale_factor": w.scale_factor,
        "occluded": occluded,
        "render_frames_skipped": skipped,
    })
}

fn mobile_screen_json(screen: &MobileScreen) -> Value {
    json!({
        "orientation": screen.orientation.as_str(),
        "defer_system_edge_gestures": screen.defer_system_edge_gestures,
        "hide_home_indicator": screen.hide_home_indicator,
    })
}

/// `window.set`'s `mobile_screen` object over the current settings; `None` when it is not given.
fn mobile_screen_param(world: &World, params: &Value) -> Result<Option<MobileScreen>, RpcError> {
    let Some(given) = params.get("mobile_screen").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let fields = given
        .as_object()
        .ok_or_else(|| RpcError::wrong_type("mobile_screen", "an object"))?;
    let known = ["orientation", "defer_system_edge_gestures", "hide_home_indicator"];
    if let Some(key) = fields.keys().find(|key| !known.contains(&key.as_str())) {
        return Err(unknown_value("mobile_screen", key, &known.join(", ")));
    }
    let mut screen = world.get_resource::<MobileScreen>().copied().unwrap_or_default();
    if let Some(name) = opt_str(given, "orientation")? {
        screen.orientation = ScreenOrientation::parse(name)
            .map_err(|_| unknown_value("orientation", name, "landscape, portrait, all"))?;
    }
    if let Some(defer) = opt_bool(given, "defer_system_edge_gestures")? {
        screen.defer_system_edge_gestures = defer;
    }
    if let Some(hide) = opt_bool(given, "hide_home_indicator")? {
        screen.hide_home_indicator = hide;
    }
    Ok(Some(screen))
}

/// Adds the full-screen settings of a mobile window: the requested ones, and those the open window
/// has (`null` where the platform ignores them).
fn with_mobile_screen(world: &World, mut body: Value) -> Value {
    let requested = world.get_resource::<MobileScreen>().copied().unwrap_or_default();
    let applied = world.get_resource::<MobileScreenApplied>().and_then(|a| a.0);
    body["mobile_screen"] = mobile_screen_json(&requested);
    body["mobile_screen_applied"] = applied.as_ref().map_or(Value::Null, mobile_screen_json);
    body
}

/// Adds `extra_windows` to a `window.get` / `window.set` answer: every other `Window` entity in
/// entity order, with its title, whether it has an OS window, and the typed refusal when the platform
/// or the OS declined to open one (ADR-14074).
fn with_extra_windows(world: &mut World, primary: Entity, mut body: Value) -> Value {
    let mut q = world.query::<(Entity, &Window, Option<&ExtraWindowRefused>)>();
    let handles = world.get_resource::<WindowHandles>();
    let mut extra: Vec<(Entity, Value)> = q
        .iter(world)
        .filter(|(entity, ..)| *entity != primary)
        .map(|(entity, window, refused)| {
            let row = json!({
                "entity": entity.to_bits(),
                "title": window.title,
                "os_window": handles.is_some_and(|h| h.get(entity).is_some()),
                "refused": refused.map(|r| r.reason.code()),
            });
            (entity, row)
        })
        .collect();
    extra.sort_unstable_by_key(|(entity, _)| *entity);
    if let Value::Object(map) = &mut body {
        map.insert(
            "extra_windows".to_owned(),
            Value::Array(extra.into_iter().map(|(_, row)| row).collect()),
        );
    }
    body
}

/// `window.get`: the primary window's settings, effective cursor grab and current surface size.
#[doc(hidden)]
pub fn window_get(world: &mut World) -> Result<Value, RpcError> {
    let entity = primary_window(world)?;
    let occluded = os_occluded(world, entity);
    let skipped = frames_skipped(world, entity);
    let window = world
        .get::<Window>(entity)
        .ok_or_else(|| RpcError::internal("the primary window lost its Window component"))?;
    let grab = world.get::<CursorGrabState>(entity);
    let release = world.get_resource::<CursorRelease>();
    let body = window_json(
        window,
        world.get::<WindowStatus>(entity),
        grab,
        release,
        occluded,
        skipped,
    );
    let body = with_mobile_screen(world, body);
    Ok(with_extra_windows(world, entity, body))
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(RpcError::wrong_type(key, "a boolean")),
    }
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(RpcError::wrong_type(key, "a string")),
    }
}

fn opt_edge(params: &Value, key: &str) -> Result<Option<f64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v.as_f64().ok_or_else(|| RpcError::wrong_type(key, "a number"))?;
            if !n.is_finite() || n < 1.0 || n > MAX_WINDOW_EDGE {
                return Err(RpcError::new(
                    protocol::INVALID_PARAMS,
                    "window_size_invalid",
                    format!("`{key}` {n} is outside 1..={MAX_WINDOW_EDGE} logical pixels"),
                    "pass a logical size between 1 and 16384",
                ));
            }
            Ok(Some(n))
        }
    }
}

/// `window.set { title?, width?, height?, mode?, monitor?, present_mode?, resizable?,
/// decorations?, cursor_visible?, cursor_grab?, ime_enabled?, mobile_screen? }`: every given field
/// is checked before any is applied; returns the window as `window.get` does.
#[doc(hidden)]
pub fn window_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = primary_window(world)?;
    let title = opt_str(params, "title")?;
    if title.is_some_and(|t| t.len() > 4096) {
        return Err(RpcError::new(
            protocol::INVALID_PARAMS,
            "window_value_unknown",
            "`title` is longer than 4096 bytes",
            "pass a shorter title",
        ));
    }
    let width = opt_edge(params, "width")?;
    let height = opt_edge(params, "height")?;
    let mode = match opt_str(params, "mode")? {
        None => None,
        Some("windowed") => Some(WindowMode::Windowed),
        Some("borderless_fullscreen") => Some(WindowMode::BorderlessFullscreen),
        // The monitor's largest mode on the current monitor; display.set_fullscreen picks a size,
        // refresh and monitor and persists the choice (ADR-10274).
        Some("exclusive_fullscreen") => Some(WindowMode::ExclusiveFullscreen(Default::default())),
        Some(other) => {
            return Err(unknown_value(
                "mode",
                other,
                "windowed, borderless_fullscreen, exclusive_fullscreen",
            ));
        }
    };
    let monitor = monitor_selector_param(params)?;
    let present_mode = match opt_str(params, "present_mode")? {
        None => None,
        Some("vsync") => Some(PresentMode::Vsync),
        Some("vsync_relaxed") => Some(PresentMode::VsyncRelaxed),
        Some("immediate") => Some(PresentMode::Immediate),
        Some(other) => {
            return Err(unknown_value(
                "present_mode",
                other,
                "vsync, vsync_relaxed, immediate",
            ));
        }
    };
    let cursor_grab = match opt_str(params, "cursor_grab")? {
        None => None,
        Some("none") => Some(CursorGrab::None),
        Some("confined") => Some(CursorGrab::Confined),
        Some("locked") => Some(CursorGrab::Locked),
        Some(other) => return Err(unknown_value("cursor_grab", other, "none, confined, locked")),
    };
    let resizable = opt_bool(params, "resizable")?;
    let decorations = opt_bool(params, "decorations")?;
    let cursor_visible = opt_bool(params, "cursor_visible")?;
    let ime_enabled = opt_bool(params, "ime_enabled")?;
    let occluded = os_occluded(world, entity);
    let skipped = frames_skipped(world, entity);
    let mobile_screen = mobile_screen_param(world, params)?;
    let mut window = world
        .get_mut::<Window>(entity)
        .ok_or_else(|| RpcError::internal("the primary window lost its Window component"))?;
    if let Some(t) = title {
        window.title = t.to_owned();
    }
    if let Some(w) = width {
        window.logical_size.0 = w;
    }
    if let Some(h) = height {
        window.logical_size.1 = h;
    }
    if let Some(m) = mode {
        window.mode = m;
    }
    if let Some(m) = monitor {
        window.monitor = Some(m);
    }
    if let Some(p) = present_mode {
        window.present_mode = p;
    }
    if let Some(g) = cursor_grab {
        window.cursor_grab = g;
    }
    if let Some(b) = resizable {
        window.resizable = b;
    }
    if let Some(b) = decorations {
        window.decorations = b;
    }
    if let Some(b) = cursor_visible {
        window.cursor_visible = b;
    }
    if let Some(b) = ime_enabled {
        window.ime_enabled = b;
    }
    if let Some(screen) = mobile_screen {
        world.insert_resource(screen);
    }
    let window = world
        .get::<Window>(entity)
        .ok_or_else(|| RpcError::internal("the primary window lost its Window component"))?;
    let grab = world.get::<CursorGrabState>(entity);
    let release = world.get_resource::<CursorRelease>();
    let body = window_json(
        window,
        world.get::<WindowStatus>(entity),
        grab,
        release,
        occluded,
        skipped,
    );
    let body = with_mobile_screen(world, body);
    Ok(with_extra_windows(world, entity, body))
}

fn vfs(world: &World) -> Result<&Vfs, RpcError> {
    world.get_resource::<Vfs>().ok_or_else(|| {
        RpcError::new(
            protocol::UNSUPPORTED,
            "vfs_none",
            "this app has no Vfs resource",
            "add regia_platform's PlatformPlugin (DefaultPlugins has it)",
        )
    })
}

fn vfs_path(params: &Value) -> Result<VfsPath, RpcError> {
    let text = opt_str(params, "path")?.ok_or_else(|| RpcError::invalid_params("`path` is required"))?;
    VfsPath::parse(text).map_err(|e| {
        RpcError::new(
            protocol::INVALID_PARAMS,
            "vfs_path_invalid",
            format!("{text:?}: {e}"),
            "use mount://relative/path with a mount of assets, config, user, cache or logs and no `..`",
        )
    })
}

fn vfs_error(err: VfsError) -> RpcError {
    let message = err.to_string();
    match err {
        VfsError::InvalidPath { .. } => RpcError::new(
            protocol::INVALID_PARAMS,
            "vfs_path_invalid",
            message,
            "use mount://relative/path",
        ),
        VfsError::NotMounted { .. } => RpcError::new(
            protocol::NOT_FOUND,
            "vfs_not_mounted",
            message,
            "vfs.mounts lists what is mounted",
        ),
        VfsError::NotFound { .. } => RpcError::new(
            protocol::NOT_FOUND,
            "vfs_not_found",
            message,
            "vfs.list shows a directory's entries",
        ),
        VfsError::ReadOnly { .. } => RpcError::new(
            protocol::PERMISSION_DENIED,
            "vfs_read_only",
            message,
            "only user:// and cache:// are writable",
        ),
        VfsError::Unsupported(_) => RpcError::new(
            protocol::UNSUPPORTED,
            "vfs_unsupported",
            message,
            "the asset plugin installs the pak reader",
        ),
        VfsError::PakOpen { .. } => RpcError::new(
            protocol::INVALID_PARAMS,
            "vfs_pak_open",
            message,
            "pass the path of a .fpak archive",
        ),
        VfsError::Io { .. } => RpcError::new(protocol::INTERNAL_ERROR, "vfs_io", message, "see logs.read"),
    }
}

/// `vfs.mounts`: every mount point, whether something is mounted there and what backs it.
#[doc(hidden)]
pub fn mounts(world: &World) -> Result<Value, RpcError> {
    let vfs = vfs(world)?;
    let rows: Vec<Value> = MountPoint::ALL
        .iter()
        .map(|point| {
            let backend = vfs.describe_mount(*point);
            json!({
                "mount": point.as_str(),
                "mounted": backend.is_some(),
                "backend": backend,
                "writable": point.is_writable(),
            })
        })
        .collect();
    Ok(json!({ "mounts": rows, "pak_mounts": regia_platform::pak_mounts_available() }))
}

/// `vfs.exists { path }`.
#[doc(hidden)]
pub fn exists(world: &World, params: &Value) -> Result<Value, RpcError> {
    let path = vfs_path(params)?;
    let vfs = vfs(world)?;
    Ok(json!({ "path": path.to_string(), "exists": vfs.exists(&path) }))
}

/// `vfs.list { path }`: a directory's entries, sorted by name.
#[doc(hidden)]
pub fn list(world: &World, params: &Value) -> Result<Value, RpcError> {
    let path = vfs_path(params)?;
    let entries = vfs(world)?.list_dir(&path).map_err(vfs_error)?;
    let entries: Vec<Value> = entries
        .into_iter()
        .map(|e| json!({ "name": e.name, "is_dir": e.is_dir }))
        .collect();
    Ok(json!({ "path": path.to_string(), "entries": entries }))
}

/// `vfs.read { path, max_bytes? }`: the first `max_bytes` (default 65536, at most 1 MiB) of a
/// regular file, as `text` when that prefix is UTF-8, else as `base64`. Only the prefix is read.
#[doc(hidden)]
pub fn read(world: &World, params: &Value) -> Result<Value, RpcError> {
    use std::io::{Read as _, Seek as _};
    let path = vfs_path(params)?;
    let max = match params.get("max_bytes") {
        None | Some(Value::Null) => VFS_READ_DEFAULT_BYTES,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| RpcError::wrong_type("max_bytes", "a non-negative integer"))?
            .min(VFS_READ_MAX_BYTES),
    };
    let vfs = vfs(world)?;
    let io_error = |e: std::io::Error| {
        RpcError::new(
            protocol::INTERNAL_ERROR,
            "vfs_io",
            format!("{path}: {e}"),
            "see logs.read",
        )
    };
    // Opening a pipe or a device can block the world thread for ever.
    if let Some(host) = vfs.host_path(&path)
        && std::fs::metadata(&host).is_ok_and(|meta| !meta.is_file())
    {
        return Err(io_error(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        )));
    }
    let mut stream = vfs.open_stream(&path).map_err(vfs_error)?;
    let size = stream.seek(std::io::SeekFrom::End(0)).map_err(io_error)?;
    stream.rewind().map_err(io_error)?;
    let mut shown = Vec::new();
    stream.take(max).read_to_end(&mut shown).map_err(io_error)?;
    let mut out = Map::new();
    out.insert("path".into(), Value::String(path.to_string()));
    out.insert("size".into(), json!(size));
    out.insert("truncated".into(), Value::Bool(size > max));
    match std::str::from_utf8(&shown) {
        Ok(text) => out.insert("text".into(), Value::String(text.to_owned())),
        Err(_) => out.insert("base64".into(), Value::String(crate::image::base64(&shown))),
    };
    Ok(Value::Object(out))
}

/// `vfs.mount_pak { mount, pak }`: mounts a `.fpak` archive read-only at `mount`. `pak` must lie
/// under the allowed roots (the project, the temp directory, the working directory or an
/// `output_roots` entry).
#[doc(hidden)]
pub fn mount_pak(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mount = opt_str(params, "mount")?.ok_or_else(|| RpcError::invalid_params("`mount` is required"))?;
    let point = MountPoint::ALL
        .iter()
        .copied()
        .find(|p| p.as_str() == mount.trim_end_matches("://"))
        .ok_or_else(|| {
            RpcError::new(
                protocol::INVALID_PARAMS,
                "vfs_path_invalid",
                format!("`mount` {mount:?} is not a mount point"),
                "pass assets, config, user, cache or logs",
            )
        })?;
    let pak = opt_str(params, "pak")?.ok_or_else(|| RpcError::invalid_params("`pak` is required"))?;
    let pak = crate::req_path::allowed_path(world, "pak", pak)?;
    let mut vfs = world.get_resource_mut::<Vfs>().ok_or_else(|| {
        RpcError::new(
            protocol::UNSUPPORTED,
            "vfs_none",
            "this app has no Vfs resource",
            "add regia_platform's PlatformPlugin (DefaultPlugins has it)",
        )
    })?;
    vfs.mount_pak(point, &pak).map_err(vfs_error)?;
    Ok(json!({ "mount": point.as_str(), "backend": vfs.describe_mount(point) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        crate::dispatch::call_in_process(world, method, params)
            .unwrap_or_else(|| panic!("{method} must answer synchronously"))
    }

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// `window.get` lists the non-primary windows with the typed refusal a fixed-window platform or
    /// a failed OS create left on them.
    #[test]
    fn window_get_lists_extra_windows_and_their_refusal() {
        let mut world = World::new();
        world.spawn((Window::default(), PrimaryWindow));
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        assert_eq!(got["extra_windows"], json!([]));
        let waiting = world
            .spawn(Window {
                title: "Map".into(),
                ..Window::default()
            })
            .id();
        let refused = world
            .spawn((
                Window::default(),
                ExtraWindowRefused {
                    reason: regia_platform::ExtraWindowRefusal::FixedWindowPlatform,
                },
            ))
            .id();
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        // Rows come in `Entity` order, which is not spawn order (the row index is stored inverted).
        let mut rows = vec![
            (
                waiting,
                json!({ "entity": waiting.to_bits(), "title": "Map", "os_window": false, "refused": null }),
            ),
            (
                refused,
                json!({ "entity": refused.to_bits(), "title": Window::default().title, "os_window": false,
                        "refused": regia_platform::WINDOW_EXTRA_FIXED_PLATFORM }),
            ),
        ];
        rows.sort_unstable_by_key(|(entity, _)| *entity);
        let want = Value::Array(rows.into_iter().map(|(_, row)| row).collect());
        assert_eq!(got["extra_windows"], want);
    }

    #[test]
    fn window_get_and_set_round_trip_through_the_dispatcher() {
        let mut world = World::new();
        assert_eq!(
            code(&call(&mut world, "window.get", json!({})).expect_err("no window")),
            "window_none"
        );
        world.spawn((Window::default(), PrimaryWindow));
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        assert_eq!(got["mode"], "windowed");
        assert_eq!(got["width"], 1280.0);
        let set = call(
            &mut world,
            "window.set",
            json!({ "title": "Arena", "width": 800, "height": 600, "mode": "borderless_fullscreen",
                    "present_mode": "immediate", "cursor_grab": "locked", "cursor_visible": false }),
        )
        .unwrap_or_else(|e| panic!("set: {e:?}"));
        assert_eq!(set["title"], "Arena");
        assert_eq!(
            (set["width"].as_f64(), set["height"].as_f64()),
            (Some(800.0), Some(600.0))
        );
        assert_eq!(set["mode"], "borderless_fullscreen");
        assert_eq!(set["present_mode"], "immediate");
        assert_eq!(set["cursor_grab"], "locked");
        assert_eq!(set["cursor_visible"], false);
        assert_eq!(call(&mut world, "window.get", json!({})).ok(), Some(set.clone()));
        // A bad field changes nothing.
        for (bad, want) in [
            (
                json!({ "title": "x", "mode": "fullscreen" }),
                "window_value_unknown",
            ),
            (json!({ "title": "x", "width": 0 }), "window_size_invalid"),
            (json!({ "title": "x", "monitor": "left" }), "window_value_unknown"),
            (
                json!({ "title": "x", "monitor": { "index": -1 } }),
                "window_value_unknown",
            ),
            (
                json!({ "title": "x", "monitor": { "name": "" } }),
                "window_value_unknown",
            ),
            (json!({ "title": "x", "height": 1e9 }), "window_size_invalid"),
        ] {
            let err = call(&mut world, "window.set", bad).expect_err("refused");
            assert_eq!(code(&err), want);
        }
        assert_eq!(call(&mut world, "window.get", json!({})).ok(), Some(set));
    }

    /// `window.set { mobile_screen }` changes only the given fields, and `mobile_screen_applied` is
    /// what the platform layer says the open window has.
    #[test]
    fn kib_ios_lifecycle_platform_window_set_changes_the_mobile_screen() {
        let mut world = World::new();
        world.spawn((Window::default(), PrimaryWindow));
        let default =
            json!({ "orientation": "all", "defer_system_edge_gestures": true, "hide_home_indicator": true });
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        assert_eq!(got["mobile_screen"], default);
        assert_eq!(got["mobile_screen_applied"], Value::Null);
        let set = call(
            &mut world,
            "window.set",
            json!({ "mobile_screen": { "orientation": "portrait", "hide_home_indicator": false } }),
        )
        .unwrap_or_else(|e| panic!("set: {e:?}"));
        let want = json!({ "orientation": "portrait", "defer_system_edge_gestures": true, "hide_home_indicator": false });
        assert_eq!(set["mobile_screen"], want);
        assert_eq!(
            set["mobile_screen_applied"],
            Value::Null,
            "nothing applied it yet"
        );
        // A refused field leaves everything, the title included, as it was.
        for (bad, want) in [
            (json!({ "orientation": "sideways" }), "window_value_unknown"),
            (json!({ "brightness": 1 }), "window_value_unknown"),
        ] {
            let err = call(
                &mut world,
                "window.set",
                json!({ "title": "x", "mobile_screen": bad }),
            )
            .expect_err("refused");
            assert_eq!(code(&err), want);
        }
        call(&mut world, "window.set", json!({ "mobile_screen": [] })).expect_err("not an object");
        world.insert_resource(MobileScreenApplied(world.get_resource::<MobileScreen>().copied()));
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        assert_eq!(got["title"], Window::default().title);
        assert_eq!(got["mobile_screen"], want);
        assert_eq!(got["mobile_screen_applied"], want);
    }

    /// `window.set { monitor }` selects the output a fullscreen window covers; `window.get`
    /// reports the selector and the monitor the window layer last used.
    #[test]
    fn window_monitor_selector_round_trips_and_reports_the_monitor_used() {
        let mut world = World::new();
        let entity = world.spawn((Window::default(), PrimaryWindow)).id();
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        assert_eq!(got["monitor"], Value::Null);
        assert_eq!(got["fullscreen_monitor"], Value::Null);
        for (param, want) in [
            (json!({ "name": "B" }), json!({ "kind": "name", "name": "B" })),
            (json!({ "index": 2 }), json!({ "kind": "index", "index": 2 })),
            (json!("primary"), json!({ "kind": "primary" })),
            (json!("current"), json!({ "kind": "current" })),
        ] {
            let set = call(
                &mut world,
                "window.set",
                json!({ "mode": "borderless_fullscreen", "monitor": param }),
            )
            .unwrap_or_else(|e| panic!("set {param}: {e:?}"));
            assert_eq!(set["monitor"], want, "{param}");
        }
        world.entity_mut(entity).insert(WindowStatus {
            fullscreen_monitor: Some(1),
            fullscreen_monitor_name: Some("B".into()),
            ..Default::default()
        });
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        assert_eq!(got["fullscreen_monitor"], 1);
        assert_eq!(got["fullscreen_monitor_name"], "B");
    }

    #[test]
    fn window_get_reports_effective_cursor_grab_fallback_error_and_release_hold() {
        use regia_platform::{
            CURSOR_GRAB_LOCKED_FALLBACK_CONFINED, CURSOR_GRAB_NOT_SUPPORTED, CursorGrabBackend,
            resolve_cursor_grab,
        };

        let mut world = World::new();
        let entity = world
            .spawn((
                Window {
                    cursor_grab: CursorGrab::Locked,
                    ..Window::default()
                },
                PrimaryWindow,
            ))
            .id();

        // Without CursorGrabState (headless/unit world), effective fields are null.
        let bare = call(&mut world, "window.get", json!({})).expect("bare window.get");
        assert_eq!(bare["cursor_grab"], "locked");
        assert_eq!(bare["cursor_grab_effective"], Value::Null);
        assert_eq!(bare["cursor_grab_backend"], Value::Null);
        assert_eq!(bare["cursor_grab_fallback"], Value::Null);
        assert_eq!(bare["cursor_grab_error"], Value::Null);
        assert_eq!(bare["cursor_grab_held"], false);
        assert_eq!(bare["cursor_image"], Value::Null, "the default arrow");

        let crosshair = regia_platform::CursorImage::new(vec![255; 32 * 32 * 4], (32, 32), (16, 15))
            .unwrap_or_else(|e| panic!("{e}"));
        world.get_mut::<Window>(entity).expect("window").cursor_image = Some(crosshair);
        let custom = call(&mut world, "window.get", json!({})).expect("custom cursor window.get");
        assert_eq!(
            custom["cursor_image"],
            json!({ "width": 32, "height": 32, "hotspot_x": 16, "hotspot_y": 15 })
        );
        world.get_mut::<Window>(entity).expect("window").cursor_image = None;

        // With CursorGrabState reflecting an X11 Locked -> Confined fallback.
        let mut state = CursorGrabState::for_backend(CursorGrabBackend::X11);
        let applied =
            resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::X11, |_| Ok(())).expect("x11");
        state.record_applied(applied, false);
        world.entity_mut(entity).insert(state);

        let got = call(&mut world, "window.get", json!({})).expect("fallback window.get");
        assert_eq!(got["cursor_grab"], "locked");
        assert_eq!(got["cursor_grab_effective"], "confined");
        assert_eq!(got["cursor_grab_backend"], "x11");
        assert_eq!(got["cursor_grab_fallback"], CURSOR_GRAB_LOCKED_FALLBACK_CONFINED);
        assert_eq!(got["cursor_grab_error"], Value::Null);
        assert_eq!(got["cursor_grab_held"], false);

        // Typed error from an unsupported backend is surfaced without clobbering effective mode.
        let err = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Android, |_| Ok(()))
            .expect_err("android unsupported");
        world
            .get_mut::<CursorGrabState>(entity)
            .expect("state")
            .record_error(err, false);
        let failed = call(&mut world, "window.get", json!({})).expect("error window.get");
        assert_eq!(failed["cursor_grab_effective"], "confined");
        assert_eq!(failed["cursor_grab_error"]["code"], CURSOR_GRAB_NOT_SUPPORTED);
        assert_eq!(failed["cursor_grab_error"]["requested"], "locked");
        assert_eq!(failed["cursor_grab_error"]["attempted"], "locked");
        assert_eq!(failed["cursor_grab_error"]["backend"], "android");
        assert!(
            failed["cursor_grab_error"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty())
        );

        // Release hold frees the cursor and clears the error while Window::cursor_grab stays Locked.
        let released =
            resolve_cursor_grab(CursorGrab::None, CursorGrabBackend::X11, |_| Ok(())).expect("release");
        world.insert_resource(CursorRelease(true));
        world
            .get_mut::<CursorGrabState>(entity)
            .expect("state")
            .record_applied(released, true);
        let held = call(&mut world, "window.get", json!({})).expect("held window.get");
        assert_eq!(held["cursor_grab"], "locked");
        assert_eq!(held["cursor_grab_effective"], "none");
        assert_eq!(held["cursor_grab_fallback"], Value::Null);
        assert_eq!(held["cursor_grab_error"], Value::Null);
        assert_eq!(held["cursor_grab_held"], true);
    }

    #[test]
    fn window_get_drops_stale_fallback_when_failed_request_matches_effective_mode() {
        use regia_platform::{
            CURSOR_GRAB_LOCKED_FALLBACK_CONFINED, CURSOR_GRAB_OS_ERROR, CursorGrabBackend, CursorGrabError,
            CursorGrabErrorKind, resolve_cursor_grab,
        };

        let mut world = World::new();
        let entity = world
            .spawn((
                Window {
                    cursor_grab: CursorGrab::Locked,
                    ..Window::default()
                },
                PrimaryWindow,
            ))
            .id();

        // X11 applies Locked as Confined.
        let mut state = CursorGrabState::for_backend(CursorGrabBackend::X11);
        let applied =
            resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::X11, |_| Ok(())).expect("x11");
        state.record_applied(applied, false);
        world.entity_mut(entity).insert(state);
        let got = call(&mut world, "window.get", json!({})).expect("fallback window.get");
        assert_eq!(got["cursor_grab_fallback"], CURSOR_GRAB_LOCKED_FALLBACK_CONFINED);

        // A later Confined request that the X server refuses: requested and effective are both
        // `confined`, so no fallback is in effect.
        world.get_mut::<Window>(entity).expect("window").cursor_grab = CursorGrab::Confined;
        let err = CursorGrabError::new(
            CursorGrab::Confined,
            CursorGrab::Confined,
            CursorGrabBackend::X11,
            CursorGrabErrorKind::Os,
            "confine location not viewable",
        );
        world
            .get_mut::<CursorGrabState>(entity)
            .expect("state")
            .record_error(err, false);
        let failed = call(&mut world, "window.get", json!({})).expect("error window.get");
        assert_eq!(failed["cursor_grab"], "confined");
        assert_eq!(failed["cursor_grab_effective"], "confined");
        assert_eq!(failed["cursor_grab_error"]["code"], CURSOR_GRAB_OS_ERROR);
        assert_eq!(failed["cursor_grab_fallback"], Value::Null);
    }

    /// `occluded` is the OS's last occlusion report on the window: false with no report, true
    /// once the window layer stored one.
    #[test]
    fn window_get_reports_the_os_occlusion() {
        let mut world = World::new();
        let entity = world.spawn((Window::default(), PrimaryWindow)).id();
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        assert_eq!(got["occluded"], false, "no report: visible");
        world
            .entity_mut(entity)
            .insert(WindowOcclusion { occluded: true });
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        assert_eq!(got["occluded"], true);
        let set = call(&mut world, "window.set", json!({ "title": "Hidden" }))
            .unwrap_or_else(|e| panic!("set: {e:?}"));
        assert_eq!(set["occluded"], true, "window.set answers like window.get");
        assert_eq!(got["render_frames_skipped"], 0, "no skip yet");
        world
            .entity_mut(entity)
            .insert(RenderFramesSkipped { frames: 12 });
        let got = call(&mut world, "window.get", json!({})).unwrap_or_else(|e| panic!("get: {e:?}"));
        assert_eq!(got["render_frames_skipped"], 12);
        let set = call(&mut world, "window.set", json!({ "title": "Hidden" }))
            .unwrap_or_else(|e| panic!("set: {e:?}"));
        assert_eq!(
            set["render_frames_skipped"], 12,
            "window.set answers like window.get"
        );
    }

    #[test]
    fn vfs_methods_read_through_the_mounts() {
        let dir = regia_test_utils::unique_temp_dir("agent-vfs");
        std::fs::create_dir_all(dir.join("cfg")).unwrap_or_else(|e| panic!("{e}"));
        regia_test_utils::write_atomic(&dir.join("cfg/game.ron"), b"(lives: 3)")
            .unwrap_or_else(|e| panic!("{e}"));
        regia_test_utils::write_atomic(&dir.join("blob.bin"), &[0xff, 0xfe, 0x00, 0x01])
            .unwrap_or_else(|e| panic!("{e}"));
        let mut world = World::new();
        assert_eq!(
            code(&call(&mut world, "vfs.mounts", json!({})).expect_err("no vfs")),
            "vfs_none"
        );
        let mut vfs = Vfs::new();
        vfs.mount(MountPoint::Assets, regia_platform::DirMount::read_only(&dir));
        world.insert_resource(vfs);

        let mounts = call(&mut world, "vfs.mounts", json!({})).unwrap_or_else(|e| panic!("{e:?}"));
        let assets = &mounts["mounts"][0];
        assert_eq!(
            (assets["mount"].as_str(), assets["mounted"].as_bool()),
            (Some("assets"), Some(true))
        );
        let listed =
            call(&mut world, "vfs.list", json!({ "path": "assets://" })).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            listed["entries"],
            json!([{ "name": "blob.bin", "is_dir": false }, { "name": "cfg", "is_dir": true }])
        );
        let text = call(&mut world, "vfs.read", json!({ "path": "assets://cfg/game.ron" }))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            (text["text"].as_str(), text["size"].as_u64()),
            (Some("(lives: 3)"), Some(10))
        );
        let cut = call(
            &mut world,
            "vfs.read",
            json!({ "path": "assets://cfg/game.ron", "max_bytes": 4 }),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            (cut["text"].as_str(), cut["truncated"].as_bool()),
            (Some("(liv"), Some(true))
        );
        let blob = call(&mut world, "vfs.read", json!({ "path": "assets://blob.bin" }))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(blob["base64"], crate::image::base64(&[0xff, 0xfe, 0x00, 0x01]));
        let yes = call(&mut world, "vfs.exists", json!({ "path": "assets://cfg" }))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(yes["exists"], true);
        for (params, want) in [
            (json!({ "path": "assets://../etc/passwd" }), "vfs_path_invalid"),
            (json!({ "path": "assets://missing.txt" }), "vfs_not_found"),
            (json!({ "path": "user://saves/a.sav" }), "vfs_not_mounted"),
        ] {
            let err = call(&mut world, "vfs.read", params).expect_err("refused");
            assert_eq!(code(&err), want);
        }
        let err = call(
            &mut world,
            "vfs.mount_pak",
            json!({ "mount": "assets", "pak": dir.join("blob.bin").to_string_lossy() }),
        )
        .expect_err("not a pak");
        assert!(
            matches!(code(&err).as_str(), "vfs_pak_open" | "vfs_unsupported"),
            "{err:?}"
        );
    }

    /// `vfs.read` runs on the world thread: a pipe under a mount must be refused, not waited for.
    #[cfg(unix)]
    #[test]
    fn vfs_read_refuses_a_pipe_and_reads_only_the_prefix() {
        let code_of_pipe = crate::req_path::pipes::answers(|| {
            let dir = regia_test_utils::unique_temp_dir("agent-vfs-pipe");
            crate::req_path::pipes::pipe(&dir.join("pipe.bin"));
            let mut vfs = Vfs::new();
            vfs.mount(MountPoint::Assets, regia_platform::DirMount::read_only(&dir));
            let mut world = World::new();
            world.insert_resource(vfs);
            code(&call(&mut world, "vfs.read", json!({ "path": "assets://pipe.bin" })).expect_err("a pipe"))
        });
        assert_eq!(code_of_pipe.as_deref(), Some("vfs_io"));

        // A sparse file far above what the reply may hold: its size is told, its bytes are not read.
        let dir = regia_test_utils::unique_temp_dir("agent-vfs-big");
        let big = std::fs::File::create(dir.join("big.bin")).expect("create");
        big.set_len(64 << 20).expect("sparse");
        let mut vfs = Vfs::new();
        vfs.mount(MountPoint::Assets, regia_platform::DirMount::read_only(&dir));
        let mut world = World::new();
        world.insert_resource(vfs);
        let read = call(
            &mut world,
            "vfs.read",
            json!({ "path": "assets://big.bin", "max_bytes": 4 }),
        )
        .expect("reads");
        assert_eq!(read["size"], 64 << 20);
        assert_eq!(read["truncated"], true);
        assert_eq!(read["text"], "\0\0\0\0");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
