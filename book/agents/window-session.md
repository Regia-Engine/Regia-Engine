# Window titles and session recovery

`editor.window_state {}` (read permission) returns `title`, `unsaved`,
`floating_windows` (`serial`, `title`), `start_monitor`, `fixed_monitor` and the
effective `dialog_button_order`. `size` is the main window's inner size in logical
points (`[width, height]`) and `scale` is physical pixels per logical point. Both
are `null` until a window exists, including a headless host. `monitor` is the OS
name of the display that window is on, or `null` when headless or the window system
does not name it. `monitors` lists the startup display inventory
(`name`, `position`, `size`, `primary`); headless hosts may leave it empty.
`monitors[].size` and `monitors[].position` stay physical pixels, the same units
`editor_window_state.ron` stores. The main title includes the project name, level
file name and `*` when any document is unsaved. Floating titles include their
panel names and project. The window host uses the same title composer.

After an unclean exit, the editor starts without automatically opening the saved
session or configured startup level. `editor.reopen_session {}` (tools permission)
returns `offered`, `level`, `asset_tabs`, `safe_mode` and `status` (the latest
reopen result, including any level-open error). Choose
`editor.reopen_session { "choice": "reopen" }` to open the saved level and queue
its asset documents through their normal open routes, or
`editor.reopen_session { "choice": "skip" }` to dismiss the offer. The UI offers
Reopen and Skip; safe mode retains the offer with Reopen disabled and directs
the user to Restart normally. A clean prior exit retains automatic reopening.

A choice with no pending offer returns `session_restore_unavailable`. Reopen in
safe mode returns `session_restore_safe_mode`. Reopen with any unsaved document
returns `session_restore_dirty`. These refusals preserve the offer and current
documents. Wrong-typed or unknown `choice` values return `invalid_params`.
`status` reports level-open failures and unavailable saved documents; asset tabs
continue through the normal asynchronous open route. The startup marker stays set during reopening, so a document that crashes while
reopening is offered again rather than automatically loaded in a loop.

Use `editor.prefs_set { "values": { ... } }` and `editor.prefs_get` for these keys:

| Key | Values | Applies |
|---|---|---|
| `window.start_monitor` | `last_used` (default), `primary`, `fixed` | Next start |
| `window.fixed_monitor` | Exact display name reported by the OS | Next start with `fixed` |
| `ui.dialog_button_order` | `platform` (default), `accept_first`, `accept_last` | Next editor confirmation row |

A missing fixed display falls back to the primary display, then an available
display. A window moved to another display is centered and its size is clamped.
The platform confirmation order puts acceptance last on Linux/macOS and first
on Windows. Save all, session recovery, import, project upgrade, new-level, cache clearing
and content rename/delete confirmations use this policy. Native file pickers
keep the OS order. Preferences and session choices do not add undo entries.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.reopen_session
editor.window_state
```
