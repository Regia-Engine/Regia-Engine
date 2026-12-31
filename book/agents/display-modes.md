# Monitors, video modes and exclusive fullscreen (agents)

ADR-10274 (KI-GP-039). The window has three modes: windowed, borderless fullscreen (a monitor at its
desktop mode, the default fullscreen) and exclusive fullscreen (a monitor switches to a chosen video
mode). An options menu lists the monitors and each monitor's video modes, and saves the player's choice in
the user settings.

## Platforms

| Platform | Borderless | Exclusive |
|---|---|---|
| Windows | yes | yes: winit switches the display mode. On focus loss (alt-tab, a system dialog) the window leaves fullscreen, which gives the desktop its own mode back, and minimizes; focus returning enters the exclusive mode again. The swapchain follows the size change like any resize. |
| Linux X11 (and Xwayland, the Steam Deck in Game Mode) | yes | yes: winit sets the mode through XRandR. The window keeps its mode on focus loss (gamescope moves focus for its own overlays). |
| Linux Wayland | yes | no: Wayland gives a client no way to change an output's mode (winit 0.30 ignores the request). The window is borderless; the log says why and the note is `exclusive_unavailable_wayland`. |
| macOS | yes: the window enters its own fullscreen space | yes: winit captures the display and sets the mode. What winit does on the maintainers' Mac is recorded in the work report of ADR-10274. |
| Android | always | no: the window is always the whole screen. A request is kept as fullscreen with the note `exclusive_unavailable_fixed_window`; windowed is refused (`window_mode_fixed`). `fullscreen_only` is `true`. |

## The monitor of a borderless window

`Window::monitor: Option<MonitorSelector>` (ADR-14603) chooses the monitor a fullscreen window opens on:
`Current` (the default, also what `None` means), `Primary`, `ByName(String)` (the OS name from
`display.list_monitors`) or `ByIndex(u32)` (the index there). The engine resolves it against the monitor list
and always hands winit that monitor's handle: it never sends a borderless request without a monitor, which
would leave the choice to the compositor or window manager. A selector that names no connected monitor falls back to the current monitor,
then the primary, then the first listed, with the note `monitor_not_found`. With no monitor listed at all the
window stays windowed and the refusal code is `fullscreen_no_monitor`; a window created that way tries again on
its first frame, and later the request is planned again when the mode or the monitor selection changes.

Before the window exists it is on no monitor, so `Current` opens it on the primary monitor (the first listed
when the OS names none). `window.get` and `display.list_monitors` report the monitor in use as
`fullscreen_monitor` (an index) and `fullscreen_monitor_name` (`null` while windowed).

<!-- ignore-reason: a startup snippet of the game's app, shown without the rest of the setup -->
```rust,ignore
app.insert_resource(WindowSettings {
    window: Window {
        mode: WindowMode::BorderlessFullscreen,
        monitor: Some(MonitorSelector::ByName("DP-2".into())),
        ..Default::default()
    },
});
```

## The closest mode

`regia_platform::choose_video_mode` picks the mode a monitor offers that is closest to the request: the
smallest size distance (sum of the per-axis differences), then the closest aspect ratio, then the closest
refresh rate (the highest when none is asked for), then the deeper color, then the earlier mode. Without a
size it takes the largest mode (the native resolution of a flat panel).
Planning compares every mode in the orientation of the monitor's desktop (`choose_video_mode_on`): a rotated
panel lists its native mode in panel orientation (the Steam Deck under Xwayland: desktop 1280x800, native mode
800x1280, the emulated modes landscape), so on a landscape desktop a portrait mode is compared turned.

## The output size before the switch

`regia_platform::FullscreenOutputs` answers the size in physical pixels the next fullscreen switch will give
(ADR-20134), so a game sizes its render targets once, before it switches. It is filled with `Monitors` when the
primary window opens, so a `Startup` system can read it. A 3840x2160 monitor at 150 percent answers 3840x2160: the
size is physical already, never multiply or divide it by the scale factor.

<!-- ignore-reason: a system of the game's app, shown without the plugin that adds it -->
```rust,ignore
fn size_targets(monitors: Res<Monitors>, outputs: Res<FullscreenOutputs>, mut targets: ResMut<MyTargets>) {
    // The primary window's next borderless switch, without a monitor selector.
    match outputs.next_size(&monitors, WindowMode::BorderlessFullscreen, None) {
        Ok(size) => targets.allocate(size.physical_size),
        Err(code) => tracing::warn!("no fullscreen size: {code}"),
    }
}
```

- `next_size(&monitors, mode, selector)` plans the switch as the window layer does: `mode` is borderless or
  exclusive, `selector` the window's `monitor`. `size_on(&monitors, index, mode)` answers for one monitor.
- `OutputSize` has `monitor`, `monitor_name`, `physical_size`, `scale_factor`, `logical_size()`, `video_mode` (the
  mode an exclusive switch sets) and `note` (why the switch differs from the request, such as
  `exclusive_unavailable_wayland`).
- An exclusive size is the closest mode the monitor offers, in the desktop's orientation. If the OS refuses that mode
  at the switch (`exclusive_mode_refused`), the window is borderless instead.
- While an exclusive window runs, the borderless answer stays the desktop size, which is what leaving it restores.
- On Wayland the size is the compositor's logical size times its fractional scale, and `scale_factor` is that scale
  (1.5, where `MonitorInfo::scale_factor` is the output's integer scale, 2). A compositor that rounds the logical size
  gives a window a pixel off the mode, and the answer says so: 2560x1440 at 150 percent can be 2561x1440. A compositor
  without `wp_fractional_scale_v1` gives a window at the integer scale.
- Before a Wayland window is shown it is on no monitor, so without a selector the answer is for the first listed
  monitor. Read every monitor with `size_on`, or select one.
- The list is not read again when a monitor is plugged in or its scale changes: call `Monitors::request_refresh()`
  and read the answer on the next frame.

## Settings

`GameSettings.display` (`user://settings.ron`):

- `fullscreen: Option<bool>`: `Some(true)` fullscreen, `Some(false)` windowed, `None` the window's own mode.
- `exclusive: Option<ExclusiveVideoMode>`: with `fullscreen: Some(true)`, exclusive instead of borderless.
  `size: Option<(u32, u32)>` in physical pixels, `refresh_millihertz: Option<u32>`, `monitor: Option<String>`
  (the OS name from `display.list_monitors`). Files written before it load as borderless.

A named monitor that is not connected uses the current monitor (`fullscreen_note: monitor_not_found`). The
monitor list is read from the window after it opens, so a saved monitor is applied on the first frame the
list has it. `settings.get` answers `applied.display.video_mode` (the mode the monitor switched to) and
`applied.display.fullscreen_note`.

## Methods

- `display.list_monitors { refresh? }`: the monitors (`index`, `name`, `physical_size`, `position`,
  `scale_factor`, `refresh_millihertz`, `primary`, `current`, `video_modes: [{ width, height,
  refresh_millihertz, refresh_hz, bit_depth }]`), `exclusive_available`, `exclusive_unavailable`,
  `fullscreen_only`, `refreshes`, `refresh_pending`, `window` (the primary window: `mode`, `applied_mode`,
  `video_mode`, `fullscreen_fallback`, `fullscreen_monitor`, `fullscreen_monitor_name`, `exclusive_yielded`, `exclusive_yields`, `mode_requests`,
  `physical_size`) and `setting` (the saved `fullscreen` and `exclusive`). The list is read when the window
  opens, after each fullscreen change and on `refresh: true` (the new list is in the answer of a call on a
  later frame; winit sends no hot-plug event). Read only; permission `read`.
- `display.output_size { mode?, width?, height?, refresh_hz?, monitor? }`: the size the next fullscreen switch
  gives, before it is made. `mode` is `borderless` (the default) or `exclusive`; the other parameters go with
  `exclusive`, as in `display.set_fullscreen`. Answers `{ mode, next, monitors }`: `next` is the monitor the switch
  would use, `monitors` has every monitor in the order of `display.list_monitors`. Each is `{ monitor, monitor_name,
  physical_size, scale_factor, logical_size, video_mode, note }`, or `{ code }` when there is no size
  (`output_size_unknown`, `fullscreen_no_monitor`). Read only; permission `read`.
- `display.set_fullscreen { mode, width?, height?, refresh_hz?, monitor?, dry_run? }`: `mode` is `windowed`,
  `borderless`, `exclusive` or `host` (the window's own mode). `width`, `height`, `refresh_hz` and `monitor` go
  with `exclusive` only; `monitor` is a name or an index (saved as its name). Writes `GameSettings.display`
  (applied next frame, persisted like `settings.set`) unless `dry_run`. An app without the settings plugin
  gets the mode written onto its primary window instead (not persisted, `persisted: false`; `host` keeps the
  window's mode there, since no host mode is recorded). Answers `{ mode, dry_run, persisted, setting,
  planned, fullscreen_only }`; `planned.kind` is `exclusive` (with `monitor`, `monitor_name`, `video_mode`,
  `note`), `borderless` (with `monitor`, `monitor_name` and
  `fallback`, on the monitor the window's `monitor` selector resolves to), `windowed`, `host` or `refused` (with `code`). Mutating;
  permission `play`.

```json
{"method": "display.list_monitors", "params": {"refresh": true}}
{"method": "display.output_size", "params": {"mode": "borderless"}}
{"method": "display.set_fullscreen", "params": {"mode": "exclusive", "width": 1920, "height": 1080, "refresh_hz": 144}}
{"method": "display.set_fullscreen", "params": {"mode": "borderless"}}
```

`window.set { mode: "exclusive_fullscreen" }` also takes the new mode name (the largest mode on the current
monitor, not persisted); `window.get` and telemetry report `exclusive_fullscreen`.

## The panel's refresh rate in game code

`regia_platform::Monitors::current_refresh_hz()` is the refresh rate of the monitor the primary window is on, in
hertz (`None` before the window opens or when the OS gives none; ADR-10907). A game that fits its frame cap to the
panel reads it once the window is open and sets the cap at run time; the next frames are paced at it (see
[Frame pacing](frame-pacing.md), "Changing the cap while the game runs"):

<!-- ignore-reason: a system of the game's app, shown without the plugin that adds it -->
```rust,ignore
fn fit_cap(monitors: Res<Monitors>, mut pacing: ResMut<FramePacing>) {
    if let Some(hz) = monitors.current_refresh_hz().filter(|hz| (hz - 90.0).abs() < 0.5) {
        pacing.set_cap(Some(45.0)); // two refreshes a frame on a 90 Hz panel
    }
}
```

After the window moves to another monitor, call `Monitors::request_refresh()` (or `display.list_monitors
{ refresh: true }`); the list is read again on the next frame.

## Checks an agent runs

1. `display.list_monitors { refresh: true }`, then again after a frame: the monitor and its modes.
2. `display.set_fullscreen { mode: "exclusive", width, height, refresh_hz }` with a listed mode; after a frame
   or two `display.list_monitors` shows `window.applied_mode: "exclusive_fullscreen"` and `window.video_mode`,
   and `settings.get` shows `applied.display.swapchain` reconfigured at the new size.
3. `display.output_size` before a switch, then `display.set_fullscreen` with the same choice: `window.physical_size`
   in `display.list_monitors` becomes `next.physical_size`.
4. Windows: alt-tab away and back. `window.exclusive_yields` counts one, `window.exclusive_yielded` is `false`
   again, and frames keep presenting (`render.stats`).
5. Wayland: `planned.fallback` and `window.fullscreen_fallback` are `exclusive_unavailable_wayland`.

## Errors

| Code | Meaning |
|---|---|
| `display_bad_params` | An unknown parameter, a value of the wrong type, an unknown `mode`, or `width`, `height`, `refresh_hz` or `monitor` with a mode other than `exclusive` |
| `display_bad_size` | Only one of `width` and `height`, or a value outside 1 to 16384 |
| `display_bad_refresh` | `refresh_hz` is not a number above 0 and up to 1000 |
| `display_monitor_not_found` | No connected monitor has that name, or the index is out of range or names a monitor without a name |
| `display_unavailable` | `display.list_monitors`, `display.output_size`: the app has no monitor list (no platform plugin). `display.set_fullscreen`: the app has neither `GameSettings` (the settings plugin) nor a primary window |

Fallback and note codes (not errors; the window is still fullscreen): `exclusive_unavailable_wayland`,
`exclusive_unavailable_fixed_window`, `exclusive_no_video_modes`, `exclusive_mode_refused`, `monitor_not_found`.
`exclusive_no_monitor` is no longer produced (the constant stays for hosts that match on it).

`fullscreen_no_monitor` is a refusal, not a fallback: the OS listed no monitor, so the window is not fullscreen.
It is in `WindowStatus::refused` (`settings.get` `applied.display.refused`) and in `display.set_fullscreen`'s
`planned` (`kind: "refused"`).

`exclusive_mode_refused` (Windows): before the switch the window layer asks Windows whether the chosen mode
can be set (`ChangeDisplaySettingsExW` with `CDS_TEST`, which changes nothing). A session without the display (a
disconnected or remote session) or a mode the driver refuses answers no, and the window stays borderless:
winit 0.30's own switch asserts that the change succeeds, so passing such a mode on would end the process.
X11 and macOS have no such test call; winit's switch panics there too if the server refuses a listed mode.
