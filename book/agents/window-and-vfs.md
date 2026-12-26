# Window and virtual file system

The game's windows and the virtual file system through the agent protocol (spec 11 §§ 1 and 4, ADR-7232). Every
method answers on the frame it is called.

## Window

`window.get` takes no parameters and answers the primary window, plus a list of the other windows:

| Field | Meaning |
|---|---|
| `title` | Title bar text. |
| `width`, `height` | Requested size in logical pixels. |
| `mode` | `windowed`, `borderless_fullscreen` or `exclusive_fullscreen`. |
| `monitor` | The monitor a fullscreen window uses: `null` (the current one), `{ "kind": "current" }`, `{ "kind": "primary" }`, `{ "kind": "name", "name" }` or `{ "kind": "index", "index" }` (ADR-14603). |
| `fullscreen_monitor`, `fullscreen_monitor_name` | Index and OS name of the monitor the window is fullscreen on (`null` while windowed or before the window opens). |
| `present_mode` | `vsync`, `vsync_relaxed` or `immediate`. |
| `resizable`, `decorations` | The user can resize; the OS draws a title bar and borders. |
| `cursor_visible`, `cursor_grab` | The cursor shows over the window; requested grab mode (`none`, `confined` or `locked`). |
| `cursor_grab_effective` | The grab mode actually in effect on the OS window (`none`, `confined`, `locked`, or `null` when headless). |
| `cursor_grab_backend` | The windowing backend handling cursor grab (`windows`, `x11`, `wayland`, `macos`, `android`, `other`, or `null` when headless). |
| `cursor_grab_fallback` | Fallback code when the effective mode came from a platform fallback for the current request (`locked_fallback_confined` or `confined_fallback_locked`), else `null`. A failed request whose mode equals `cursor_grab_effective` reports `null`. |
| `cursor_grab_error` | Typed error object `{ code, requested, attempted, backend, message }` when the last grab attempt failed (`cursor_grab_not_supported`, `cursor_grab_os_error`, `cursor_grab_ignored`), else `null`. |
| `cursor_grab_held` | `true` while `CursorRelease` (for example a system overlay) holds the cursor free regardless of `cursor_grab`. |
| `cursor_image` | The custom cursor image set on `Window::cursor_image`, as `{ width, height, hotspot_x, hotspot_y }` in pixels, or `null` for the system's default arrow. Read-only here; a game sets it in Rust ([Input: custom cursor image](../user-guide/input.md#custom-cursor-image)). |
| `ime_enabled` | IME text input. |
| `mobile_screen` | `{ orientation, defer_system_edge_gestures, hide_home_indicator }`: full-screen settings of an iOS window. `window.set` changes only the fields given. `mobile_screen_applied` is what the open window has, `null` on platforms that ignore them. See [live screen settings](kib-ios-lifecycle-platform.md#live-screen-settings). |
| `app_id` | The desktop's application id (`null` = `regia.<executable name>`). Set at window creation only. |
| `physical_width`, `physical_height`, `scale_factor` | The current surface, kept up to date by the platform layer. |
| `occluded` | The OS last reported the window hidden from view: minimized, on another virtual desktop, or covered where the OS tells. macOS, iOS, X11 and the web report it; Windows, Wayland and Android send no occlusion reports, so it stays `false` there. |
| `render_frames_skipped` | Frames that skipped acquire and present while the window was occluded or minimized (ADR-16437). `0` until a frame is skipped. Simulation and fixed steps keep running. |
| `extra_windows` | Every other `Window` entity, in entity order: `{ entity, title, os_window, refused }`. See [Extra windows](#extra-windows). |

### Cursor grab fallback (ADR-11565)

Every grab request runs through the `platform/<os>.rs` seam and ends in either a working OS grab mode or a typed error (`cursor_grab_error`), never a silent no-op:

| Backend | Requested `locked` | Requested `confined` | Fallback code |
|---|---|---|---|
| `windows` | `locked` (`confined` only if winit returns `NotSupported` for `locked`) | `confined` | `locked_fallback_confined` (only after `NotSupported`) |
| `x11` (incl. Xwayland) | applied as `confined` | `confined` | `locked_fallback_confined` |
| `wayland` | `locked` (`confined` only if winit returns `NotSupported` for `locked`) | `confined` | see below |
| `macos` | `locked` | applied as `locked` | `confined_fallback_locked` |
| `android` | error `cursor_grab_not_supported` (`effective` stays `none`) | error `cursor_grab_not_supported` | — |

A transient refusal (`cursor_grab_os_error`, `cursor_grab_ignored`; for example an unfocused window) never steps to the
fallback mode: `cursor_grab_error.attempted` names the mode passed to the windowing toolkit (on `x11` a `locked`
request attempts `confined`; on `macos` a `confined` request attempts `locked`) and the grab is retried on a later frame.

Wayland: winit 0.30.13 answers `locked` and `confined` alike. Without the compositor's `zwp_pointer_constraints_v1`
both are refused, so `locked` ends in `cursor_grab_not_supported` (`attempted: "confined"`), not in a confine. With it
both are accepted and winit returns before the compositor confirms the lock, so `cursor_grab_effective` is `locked`
with `cursor_grab_fallback: null` even if the compositor later refuses the lock. A compositor refusal of the lock alone
is not reported.

```json
{ "method": "window.get", "params": {} }
→ { "title": "Regia Engine", "width": 1280.0, "height": 720.0, "mode": "windowed", "monitor": null, "fullscreen_monitor": null, "fullscreen_monitor_name": null, "present_mode": "vsync", "resizable": true, "decorations": true, "cursor_visible": false, "cursor_grab": "locked", "cursor_grab_effective": "confined", "cursor_grab_backend": "x11", "cursor_grab_fallback": "locked_fallback_confined", "cursor_grab_error": null, "cursor_grab_held": false, "cursor_image": null, "ime_enabled": false, "app_id": null, "physical_width": 1280, "physical_height": 720, "scale_factor": 1.0, "mobile_screen": { "orientation": "all", "defer_system_edge_gestures": true, "hide_home_indicator": true }, "mobile_screen_applied": null, "occluded": false, "render_frames_skipped": 0 }
```

`window.set` takes any of `title` (at most 4096 bytes), `width`, `height` (logical pixels, 1 through 16384), `mode`,
`monitor`, `present_mode`, `resizable`, `decorations`, `cursor_visible`, `cursor_grab`, `ime_enabled` and `mobile_screen`. `monitor` is
`"current"`, `"primary"`, `{ "name": "<OS name>" }` or `{ "index": <n> }` (see
[the monitor of a borderless window](display-modes.md#the-monitor-of-a-borderless-window)); a fullscreen window moves
to it on the next frame, and it is not saved in the user settings. It checks every given
field before it applies any, so a refused call changes nothing. It answers like `window.get` with the requested
values. The platform layer applies them to the OS window in `PostUpdate`, so `physical_width` and
`cursor_grab_effective` update a frame later: wait one frame (`play.step` or `wait_until`) before reading them.

```json
{ "method": "window.set", "params": { "width": 1280, "height": 720, "mode": "windowed", "cursor_grab": "none" } }
{ "method": "window.set", "params": { "mode": "borderless_fullscreen", "monitor": { "name": "DP-2" } } }
```

### Extra windows

Every `Window` entity besides the primary gets its own OS window and render surface on desktop (ADR-14074). It opens
visible on the frame after the spawn and gets its surface in the next `PreUpdate`; despawning the entity, or removing
its `Window`, closes the OS window and drops the surface. The `window.*` settings and `window.set` address the primary
window only. Closing an extra window from the title bar sends `WindowCloseRequested` and nothing else: the game
despawns the entity to close it.

A window that does not open carries `ExtraWindowRefused` and is not asked for again until the component is removed.
`refused` in `extra_windows` names the reason:

| Code | Meaning |
|---|---|
| `window_extra_fixed_platform` | Android and iOS have one OS window; the entity stays a plain component. |
| `window_extra_create_failed` | The OS refused to create the window; the log has its error. |

`os_window` is `true` while the entity has an OS window, `false` while it waits for the next frame, after a refusal and
in a headless run.

```json
{ "method": "window.get", "params": {} }
→ { "title": "Regia Engine", …, "extra_windows": [{ "entity": 4294967307, "title": "Map", "os_window": true, "refused": null }] }
```

## Virtual file system

Paths are `mount://relative/path` with a mount of `assets`, `config`, `user`, `cache` or `logs`; `..`, backslashes,
`:` inside a segment, control characters and Windows device names are refused (`vfs_path_invalid`). The methods read
through the game's own `Vfs` resource, so they reach exactly what the game can read, and `user://`, `cache://` and
`logs://` refuse symbolic links below their root as the game does.

| Method | Parameters | Answer |
|---|---|---|
| `vfs.mounts` | none | `{ mounts: [{ mount, mounted, backend, writable }], pak_mounts }`: `backend` is `dir <path>`, `pak <path> (<n> files)` or the APK's assets; `pak_mounts` says whether `vfs.mount_pak` can open archives. |
| `vfs.exists` | `path` | `{ path, exists }`. |
| `vfs.list` | `path` | `{ path, entries: [{ name, is_dir }] }`, sorted by name. |
| `vfs.read` | `path`, `max_bytes?` | `{ path, size, truncated, text }` when the first `max_bytes` (default 65536, clamped to 1048576) are UTF-8, else `base64` instead of `text`. `size` is the whole file's. |
| `vfs.mount_pak` | `mount`, `pak` | `{ mount, backend }`. Mounts a `.fpak` archive read-only at the mount point, replacing what was there. |

### Pak mounts

`Vfs::mount_pak` serves each manifest path of the pak as a file: reading `assets://textures/rock.ktx2` returns the
stored bytes of the manifest entry `assets/textures/rock.ktx2` (a cook's project-relative path; the leading `assets/`
segment is dropped, other paths are served as written), decompressed (a cooked file for cooked content, the file
itself for a raw one). Directories are the path prefixes. Writes are refused (`vfs_read_only` from the game's
`write_atomic`). `regia_platform` cannot read paks, so `regia_asset` installs the reader (`AssetPlugin` does, or
`regia_asset::install_vfs_pak_mounts()`); without it the call answers `vfs_unsupported`. The `pak` path must lie
under the allowed roots of [Safety](safety.md) (the project, the temp directory, the working directory or an
`output_roots` entry). Cooked assets are still loaded by the asset server (`assets.*`), not through the VFS.

## Errors

| Code | When |
|---|---|
| `window_none` | There is no primary window (a headless or server run). |
| `window_value_unknown` | `mode`, `present_mode` or `cursor_grab` is not one of its names, or `title` is longer than 4096 bytes. |
| `window_size_invalid` | `width` or `height` is not a finite number in 1 through 16384. |
| `vfs_none` | The app has no `Vfs` resource (no `PlatformPlugin`). |
| `vfs_path_invalid` | `path` is not a valid VFS path, or `mount` is not a mount point. |
| `vfs_not_mounted` | Nothing is mounted at the path's mount point. |
| `vfs_not_found` | The file or directory does not exist. |
| `vfs_read_only` | A write to a read-only mount (not reachable through these methods, which only read). |
| `vfs_io` | The backend failed to read (the message says why). |
| `vfs_pak_open` | `vfs.mount_pak`'s file did not open as a pak (missing, not a pak, corrupt table of contents). The previous mount stays. |
| `vfs_unsupported` | No pak reader is installed. |
| `F0002` | A parameter has the wrong type, a required one is missing, a string is over its byte limit, or `pak` lies outside the allowed roots. |

## Rust

`regia_platform::{Window, PrimaryWindow, WindowOcclusion, CursorGrab, CursorGrabState, CursorGrabBackend,
CursorGrabApplied, CursorGrabError, CursorGrabErrorKind, CursorGrabPlan, CursorRelease, plan_cursor_grab,
resolve_cursor_grab, apply_cursor_grab, Vfs, VfsPath, MountPoint, VfsError, install_pak_mount_opener,
pak_mounts_available}` and `regia_asset::{PakVfsMount, install_vfs_pak_mounts}`.

A game reads `WindowOccluded { window, occluded }`, written once per change of the OS's occlusion report (the
`occluded` field above), to pause work nobody can see. It writes `FocusWindow { window }` to ask the OS to bring the
window to the front with keyboard focus; the OS may refuse (Windows lets only the foreground process take focus and
flashes the taskbar entry instead; Wayland ignores it), and a `WindowFocused` follows when it is granted.

```rust
use regia_app::prelude::*;
use regia_platform::{FocusWindow, PrimaryWindow, WindowOccluded};

fn raise_on_match_found(primary: Query<Entity, With<PrimaryWindow>>, mut focus: MessageWriter<FocusWindow>) {
    for window in &primary {
        focus.write(FocusWindow { window });
    }
}

/// Game-side flag that skips cosmetic work while the window cannot be seen.
#[derive(Resource, Default)]
struct HiddenFromView(bool);

fn track_occlusion(mut occluded: MessageReader<WindowOccluded>, mut hidden: ResMut<HiddenFromView>) {
    for change in occluded.read() {
        hidden.0 = change.occluded;
    }
}
```

On Windows a new window also takes the executable's icon group 1 (title bar, taskbar and Alt-Tab), when the exe
carries one and the window has no icon yet; there is no API for it, the exe's resource is the source.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
vfs.exists {"path": "assets://config/net.ron"}
vfs.list {"path": "assets://"}
vfs.mount_pak {"mount": "assets", "pak": "content/base.fpak"}
vfs.mounts
vfs.read {"max_bytes": 4096, "path": "assets://config/net.ron"}
```
