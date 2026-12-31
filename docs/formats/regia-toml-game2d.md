# `Regia.toml` `[game2d]` table

The project settings of a 2D game (`docs/specs/86-2d-toolkit.md` § 15, ADR-15289). A project is a 2D project when the
table is present; without it the project runs as before (3D, every key at its default). Rust:
`regia_2d::Game2dConfig`, read once by `Sprite2dPlugin` from the project root (`$REGIA_PROJECT` or the nearest
`Regia.toml`). `regia package` copies the table into `build_info.json` as `game2d`; a packaged game starts with it
(`regia_framework::packaged_config::PackagedGame2dPlugin`, part of `DefaultPlugins`).

```toml
[game2d]
virtual_resolution = [320, 180]   # pixel-perfect target; omit to draw at window resolution
pixels_per_unit = 16
scale_mode = "integer"
smooth_scroll = false
clear_color = [0.05, 0.05, 0.08, 1.0]
sort_layers = ["background", "world", "foreground", "ui"]
lighting = false
light_bands = 0
ui_resolution = "window"
# derived when absent: pixel_art, filter, snap_sprites, grid, gravity, audio_range
```

| Key | Default | Meaning |
|---|---|---|
| `virtual_resolution` | none | `[width, height]` in whole pixels (both ≥ 1). The game draws into a target of that size and scales it to the window (pixel-perfect). Absent: draw at window resolution. |
| `pixels_per_unit` | `1` | Source pixels per world unit, a number > 0. Sets the default 2D camera's zoom. |
| `pixel_art` | `true` when `virtual_resolution` is set, else `false` | The pixel-art look; feeds the defaults of `filter` and `snap_sprites`. |
| `filter` | `"nearest"` for pixel art, else `"linear"` | Default texture filter of sprites and tiles: `"nearest"` or `"linear"`. |
| `scale_mode` | `"integer"` | How the virtual target fills the window: `"integer"` (largest whole scale, letterboxed) or `"fractional"`. |
| `smooth_scroll` | `false` | Sub-pixel camera offset at blit time. With pixel art and `smooth_scroll = false` the camera snaps to whole pixels. |
| `snap_sprites` | `pixel_art` | Snap sprite positions to the pixel grid. |
| `clear_color` | `[0, 0, 0, 1]` | Clear color of the 2D target, `[r, g, b, a]` numbers (sRGB-encoded). |
| `sort_layers` | `["default"]` | Named sort layers, back to front. At least one; names non-empty and unique. |
| `grid` | the active tile map's tile size, else `[16, 16]` | Editor grid step in world units, `[x, y]` both > 0. |
| `gravity` | `[0, -9.81 × pixels_per_unit]` | 2D gravity in world units per s², `[x, y]`. |
| `audio_range` | half the view width in world units | Distance (world units, > 0) at which a 2D sound reaches silence. Default: half of `virtual_resolution`'s width over `pixels_per_unit`; without a virtual resolution, half of a 1280-pixel view. |
| `lighting` | `false` | Turns on the 2D light pass. |
| `light_bands` | `0` | Light posterization steps, a whole number ≥ 0 (`0`: smooth). |
| `ui_resolution` | `"window"` | Where UI draws in a pixel-perfect project: `"window"` (crisp at any scale) or `"virtual"` (into the virtual target). |

Keys with a derived default stay derived until they are written: changing `virtual_resolution` or `pixels_per_unit`
later moves `pixel_art`, `filter`, `snap_sprites`, `gravity` and `audio_range` with it.

The table and every key are optional: no version bump, and the table is not a frozen format (`Regia.toml` is the
project manifest, not a § 4a content format; the same rule as `[runtime]`, ADR-7070, and `[game]`). Unknown keys are
ignored, so later settings can join the table. A key of the wrong type or out of range logs
`game2d_settings_invalid` with the key and keeps that key's default; the other keys still apply. The table must be a
standard `[game2d]` table: an inline table (`game2d = { … }`), dotted keys (`game2d.pixels_per_unit = 16`) or
sub-tables (`[game2d.x]`) read the same, but the editor refuses to rewrite them (`game2d_bad_params`).

## Runtime

`Sprite2dPlugin` reads the table once when it is added, into the `Game2dConfig` resource (source `regia_toml`, or
`default` without a table), and seeds the 2D view from it: the pixel-perfect target, the camera's whole-pixel snap,
the clear color and the camera zoom. Game code may replace the resource afterwards (source `code`); the table is
only the start value. With the table present the default audio listener follows the active 2D camera
(`audio.listener_info` reports `mode: "camera2d"`): pan is
`clamp((emitter.x − camera.x) / view_half_width, −1, 1)` and the gain uses the emitter's distance curve on the XY
distance, silent at `audio_range`; z (draw order) is ignored. The agent's `game2d.get` reports every key resolved and
its source.

A packaged game without a loose `Regia.toml` gets the defaults (a 3D project) unless game code inserts the resource.

## Editor

Project Settings ▸ 2D edits the table; `editor.project2d_get` and `editor.project2d_set` are the agent surface
(`book/agents/2d.md`, Project mode). A write replaces, adds or removes keys inside the `[game2d]` table only: every
other byte of the file (other tables, comments, key order, line endings) is kept, and the result is parsed again and
compared with the expected table before it is written. Each write is one undo step.
