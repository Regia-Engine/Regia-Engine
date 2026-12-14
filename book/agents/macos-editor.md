# macOS editor conventions (agents)

The editor follows each OS's input conventions (ADR-10152, part of ADR-8821 item 3d). On macOS Cmd is the
primary modifier, Control+click is a secondary click, the standard Mac app shortcuts work, two-finger trackpad
scroll pans the viewport and pinch zooms it, and shortcuts are drawn with the Mac glyphs. Linux and Windows keep
their behavior. The rules are pure functions of the OS (`regia_editor::os_input`), so both methods take an `os`
parameter and a Linux host can check the macOS rules. For people, see the
[editor on macOS](../user-guide/editor-guide/macos.md).

Errors are `invalid_params` with a lowercase `data.code` and a hint naming this page.

## The conventions (`editor.os_conventions`)

```json
{"method": "editor.os_conventions", "params": {"os": "macos"}}
```

`os` is `macos` or `other` (also `linux`, `windows`); without it, the host's convention. Answers:

| Field | Meaning |
|---|---|
| `os`, `host` | The convention answered for, and the host's own. |
| `primary_modifier` | `Cmd` on macOS, `Ctrl` elsewhere. |
| `secondary_click` | `right click or Control+click` on macOS, `right click` elsewhere. |
| `app_shortcuts` | `[{ chord, display, action }]`: the standard app shortcuts. macOS: `Ctrl+Q` (`⌘Q`) `quit`, `Ctrl+W` (`⌘W`) `close_window`, `Ctrl+Comma` (`⌘,`) `settings`, `Ctrl+H` (`⌘H`) `hide`, `Ctrl+Alt+H` (`⌥⌘H`) `hide_others`, `Ctrl+M` (`⌘M`) `minimize`. Empty elsewhere. |
| `shortcut_samples` | `[{ chord, display }]` for a few table chords (`Ctrl+Shift+Z` shows `⇧⌘Z` on macOS). |
| `trackpad_scroll`, `trackpad_pans` | The `camera.trackpad_scroll` preference (`auto`, `pan`, `zoom`) and whether two-finger scroll pans on `os`. |
| `native_menu_bar` | Whether the OS has a native menu bar for the editor's menus (macOS). |
| `native_menus` | `[{ title, items }]`: the native menu bar built from the menu model (`editor.menu_list`): on macOS the app menu first, then File, Create, Edit and the rest. |
| `app_menu` | macOS: `[{ title, path, key }]`: About, Settings…, Hide, Hide Others, Show All, Quit with their key glyphs. `null` elsewhere. |
| `window` | The main window's scale, or `null` before its first frame: `scale_factor` (2 on a Retina display), `pixels_per_point` (the scale factor times the UI-scale preference), `size_px`, `size_points`, `scale_changes` (how often the scale factor changed, e.g. the window moved between displays of different scale). |

Shortcut tables, the keymap file and every protocol field keep the `Ctrl+…` spelling (`Ctrl` means Cmd on macOS,
as `KeyChord` always has): only what the editor draws changes. Quit (including Dock Quit and logout via
`applicationShouldTerminate:`) goes through the window's close request, so unsaved changes ask first; `Cmd+W` closes
a focused floated panel or pinned Inspector OS window before closing the main editor; floated OS windows apply the
same `Control+click` and `⌫` remaps; disabled native menu items appear grayed via `NSMenuItemValidation`; and
binding a command to a macOS app chord reports a keymap conflict on macOS (ADR-13682). Refusal: `os_unknown`.

## Trackpad and wheel input (`editor.viewport_gesture`)

```json
{"method": "editor.viewport_gesture", "params": {"scroll": [24, -8], "mode": "pan"}}
{"method": "editor.viewport_gesture", "params": {"pinch": 1.5}}
{"method": "editor.viewport_gesture", "params": {"rotate": 0.2, "end": true}}
```

Builds the events a trackpad or wheel sends and runs them through the viewport's gesture path on the main
perspective camera (the code the viewport runs every frame for the hovered pane):

| Param | Meaning |
|---|---|
| `scroll` | `[dx, dy]` scroll delta in egui's content direction. |
| `unit` | `point` (two-finger trackpad scroll, the default) or `line` (a mouse wheel). |
| `command` | The primary modifier is held: Cmd+scroll zooms like the wheel (40 points a step). |
| `pinch` | A pinch's zoom factor, above 0: the orbit distance is divided by it (fingers apart move closer). |
| `rotate` | A twist in radians, positive clockwise: the perspective view turns about its target by the same angle. |
| `end` | The scroll phase ends (the OS's momentum is over). |
| `mode` | `auto`, `pan` or `zoom`: overrides `camera.trackpad_scroll` for this call (with `os` deciding `auto`). |

When trackpad scroll pans, point scroll pans like a pan drag of the same size (the pan invert options apply) and a
line zooms 10 % (`camera.invert_wheel` applies); in `zoom` mode the scroll is left to the wheel path (egui's
smoothed scroll, which this method does not run), so the camera does not move for it. Pinch and twist apply in every
mode. The viewport reads the raw event deltas, not egui's smoothed scroll, so the camera stops when the OS stops
sending momentum. An orthographic pane pans along its screen axes and never turns.

Answers `{ pans, gesture: { pan, wheel_lines, pinch, rotate, ended }, applied: { pan, zoom, yaw }, before, camera }`
(`camera`: `target`, `distance`, `yaw`, `pitch`). Refusals: `gesture_empty` (no scroll, pinch, rotate or end),
`gesture_bad_value` (a non-finite number, a pinch at or below 0, a scroll that is not two numbers),
`gesture_bad_unit`, `gesture_bad_mode`, `os_unknown`.

## Checking a Mac build

On the Mac, `editor.os_conventions {}` answers `host: "macos"`, and on a Retina display `window.scale_factor: 2`
with `size_px` twice `size_points`. Drag the window to a display of another scale and `scale_changes` goes up while
`size_points` stays. A script that sends `editor.viewport_gesture { scroll: [40, 0] }` and then
`{ pinch: 2 }` sees the target move and then the distance halve.
