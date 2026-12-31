# Hidden editor windows (agents)

ADR-16811. Code: `regia_editor::window_visibility` and the editor binary's event loop.

A minimized or fully covered editor window is not painted. The editor's event loop then sleeps between a few frames
instead of drawing: a person's laptop stays cool, and an agent that works while the editor is minimized pays no drawing
cost. Every agent request is still answered. A window that comes back paints and takes input at once.

## Method

| Method | Params | Does |
|---|---|---|
| `editor.window_visibility` | none | `{ supported, windows: [{ window, serial, hidden, occluded, minimized, stalled, frames_painted, frames_skipped }] }` |

```json
{"method": "editor.window_visibility", "params": {}}
```

`window` is `main`, `panel` (a floated panel's own window, `serial` as `editor.panel_instances` reports it, `null` for a
pinned Inspector) or `play` (the separate play window). `hidden` is true when any reason holds:

| Reason | Meaning |
|---|---|
| `occluded` | the window system says the window is fully covered (macOS, X11 without a compositor); macOS also reports a minimized window this way |
| `minimized` | the window is minimized, or has no area |
| `stalled` | the window system has withheld a requested redraw for 250 ms; Wayland does this for a covered or minimized window and reports nothing else |

`frames_painted` counts the frames presented to the window and `frames_skipped` the frames that ran without painting it.
`supported` is false and `windows` empty in a headless editor, which has no windows.

## What runs while the main window is hidden

| Work | Rate |
|---|---|
| nothing is wanted: file watches, autosave, background tasks | 1 frame a second |
| an agent request | one frame at once, then 10 a second for one second |
| play in the editor's viewport | 60 steps a second, no drawing |
| play in a visible play window | the play window's own rate |
| a visible floated panel | up to 60 frames a second while it animates, plays or takes input |
| `seeing.screenshot` of the editor window | drawn off screen, 16 frames before the picture is taken so anti-aliasing settles |

A realtime viewport does not draw while hidden. A run with `--exit-after-frames` and a measuring run keep drawing, off
screen, because they count drawn frames.

## Limits

- Windows does not report a fully covered window, so only a minimized one stops painting there.
- Most X11 compositors never report a covered window; a minimized one is found within 250 ms.

## Tests

`cargo test -p regia_editor --lib window_visibility`, `cargo test -p regia_editor --test window_occlusion`,
`cargo test -p regia_editor --test pane_texture a_hidden_window`.
