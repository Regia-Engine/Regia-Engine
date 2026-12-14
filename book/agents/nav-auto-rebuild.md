# Navigation that rebuilds while editing

While the [navigation preview](viewport-flags.md) of the open level is shown, the editor keeps it up to date
as you edit (ADR-13247). An edit that moves, adds, deletes or reshapes a nav source marks the nav tiles it
touches dirty, and once the level has stayed unedited for a short delay the preview rebuilds on a worker as
job `nav_preview:<n>`, without pressing Build.

The nav sources are the ones the preview bakes: static, non-sensor colliders (box, mesh and heightfield
shapes) and terrains. Nav area volumes (`NavAreaZone`) count too. For each edit the old footprint and the
new one both mark tiles, so a wall dragged across the level dirties the tiles it left as well as the ones it
reached. The tiles are the streaming cook's (`StreamNavCook`: `tile_size` cells of `cell_size` metres,
16 m by default).

## In the editor

- **Show ▸ Rebuild navigation while editing** turns it on or off. It is the `nav.auto_rebuild` preference,
  saved with the other editor preferences, and it is not an undo step.
- **Edit ▸ Preferences… ▸ Navigation** holds the same switch and the delay, `nav.rebuild_delay_ms`
  (0 to 10000, default 500). Each edit restarts the wait, so a drag rebuilds once, after it stops.
- **Show ▸ Navigation** outlines the dirty tiles in orange on the floor of the preview, and the tiles the
  running rebuild covers until it finishes. The Show menu also says how many tiles wait or rebuild.

It runs only while it has something to update: the preference is on, the level has an undo stack, and a
preview of this level is shown (or Show ▸ Navigation is on) and is not stale. Detection costs one integer
compare on a frame without an edit; while a drag goes on, the footprints are read at most every 0.1 s.

The rebuild is the preview's whole-level bake. The dirty tiles show where the edit was and which part of the
preview it changes. When the last nav source is deleted, the preview is cleared and `last_error` reads
`nav_preview_no_geometry`.

## Preferences

| Key | Kind | Default | Meaning |
|---|---|---|---|
| `nav.auto_rebuild` | bool | `true` | Rebuild the navigation preview while editing. |
| `nav.rebuild_delay_ms` | int, 0..=10000 | `500` | Quiet time after the last edit before the rebuild starts. |

Set them with `editor.prefs_set`:

```json
{ "values": { "nav.auto_rebuild": true, "nav.rebuild_delay_ms": 250 } }
```

## `editor.nav_auto_rebuild`

| Param | Kind | Meaning |
|---|---|---|
| `flush` | boolean, optional | `true` starts the pending rebuild now instead of after the delay. |

The result:

| Key | Meaning |
|---|---|
| `enabled` | The `nav.auto_rebuild` preference. |
| `delay_ms` | The `nav.rebuild_delay_ms` preference. |
| `active` | Whether edits are being watched now (see the conditions above). |
| `tile_size_m` | The side of one nav tile, metres. |
| `pending` | Edits are waiting for the delay. |
| `dirty_tiles` | The dirty tiles as `[x, z]` tile coordinates. |
| `dirty_overflow` | An edit covered more than 4096 tiles; the rebuild still covers the whole level. |
| `rebuilding` | The running rebuild's job id, or null. |
| `rebuilding_tiles` | The tiles the running rebuild covers. |
| `rebuilds` | How many rebuilds this has started. |
| `last_error` | The code of the last rebuild that could not start (a `nav_preview_*` code), or null. |

```json
{ "flush": true }
→ { "enabled": true, "delay_ms": 500, "active": true, "tile_size_m": 16, "pending": false,
    "dirty_tiles": [], "dirty_overflow": false, "rebuilding": "nav_preview:3",
    "rebuilding_tiles": [[-1, -1], [-1, 0]], "rebuilds": 1, "last_error": null }
```

Follow the rebuild with `agent.job_status`, or `editor.nav_preview` for the finished mesh.

## Error codes

| Code | When |
|---|---|
| `nav_auto_rebuild_bad_params` | `flush` is not a boolean. |
| `nav_auto_rebuild_inactive` | `flush: true` while rebuilding is off or there is no preview to rebuild. |
| `nav_auto_rebuild_busy` | `flush: true` while a navigation preview bake is running. |

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.nav_auto_rebuild
```
