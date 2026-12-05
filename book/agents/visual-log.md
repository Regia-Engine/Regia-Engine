# Selected-object debug overlay and visual log

Use `editor.debug_overlay` to inspect the active world's primary selection and
`editor.visual_log` to replay recorded per-entity shapes. Both change transient view
state, need `read` permission, and leave scene documents and undo history untouched.
The Selected Object Debug and Visual Log tabs are available through the editor layout.

## Selected object

`editor.debug_overlay { entity?, on? }` toggles the overlay with boolean `on` and
optionally makes the full numeric `entity` id the primary selection. Empty params
read state. The viewport and Outliner share that selection; no independent target
is kept by the panel. During play, use a play-world id, not an edit-world id.

The result contains `on`, `entity`, `source` (`edit` or `play`), `labels`,
`shape_count`, `snapshots`, `queued` and `reason`. In play a selection is queued to
the next editor frame; read again after that frame. A queued entity that has gone
away reports `reason: "entity_not_found"` without selecting another object.

Data includes perception cones and hearing radius, perceived targets, the active
state-tree path, smart-object claims, remaining navigation waypoints, running
abilities and unsuspended applied effects. The compact panel and world-space
label share the same text. Collection rows are capped at 128 per category. Disabled overlays do
no gameplay queries. Colors use the editor's existing overlay theme tokens.

Keyboard: Tab to **Show selected object debug data**, then Space toggles it.
The panel inherits `appearance.ui_scale`.

## Record in a game

Add the `visual-log` feature to `regia_framework` and install
`regia_framework::visual_log::VisualLogPlugin`. Play-in-editor installs it for you.
A system can take `ResMut<VisualLog>` and use:

<!-- ignore-reason: fragment of a game system: `entity`, `log`, `start`, `end`, `position` and `shape` come from the system, and the macro only expands with the `visual-log` feature -->
```rust,ignore
regia_framework::debug_log!(entity, line, log, start, end);
regia_framework::debug_log!(entity, text, log, position, "Reached destination");
regia_framework::debug_log!(entity, shape, log, shape);
```

`shape` is `VisualShape::Line { from, to }` or `VisualShape::Text { at, text }`.
Coordinates are world space. Non-finite coordinates are refused and counted.
The plugin advances frames in `First`, once per app update; `Update` systems log
after it. A logging system placed in `First` must run after `VisualLogFrame`.
Explicit producers can use `VisualLog::begin_frame(frame)` without the plugin.
Repeating a frame preserves its entries; a backwards frame clears the old session.

The ring defaults to **120 frames × 128 entries per frame**, including empty
frames. `VisualLog::new(frames, entries_per_frame)` clamps limits to 1–4096 frames
and 1–1024 entries per frame. Oldest frames are evicted, excess entries within a
frame are dropped, and text is truncated to 512 UTF-8 bytes at a character boundary.
Full entity ids include the generation; despawning does not erase history.
The ring itself is never written to disk; `editor.visual_log { save }` writes a copy
as a `.vislog` recording (see "Save and open a recording").

Shipping: omit `visual-log`. The ring module, its plugin and the in-memory
storage are absent. `debug_log!` becomes an empty expansion: even its argument
expressions are neither evaluated nor type-checked. It must not carry gameplay
side effects. The `.vislog` codec (`regia_framework::visual_log_file`) stays
compiled either way: the format registry and the fuzz targets use it without
the feature (ADR-10532).
Gate recorder-specific imports and system parameters with the game's development
feature too, or keep the entire resource access inside the macro argument:

<!-- ignore-reason: fragment of an exclusive system: `entity`, `world`, `start` and `end` come from the caller -->
```rust,ignore
regia_framework::debug_log!(
    entity, line,
    world.resource_mut::<regia_framework::visual_log::VisualLog>(),
    start, end
);
```

That resource lookup is also erased when `visual-log` is absent.

## Scrub the recording

`editor.visual_log { entities?, frame? }` selects an array of full numeric entity
ids (maximum 256) and an unsigned integer frame. Duplicate ids are collapsed.
An empty `entities` array draws nothing. A missing or evicted frame draws nothing;
there is no nearest-frame substitution. Empty params read/refresh the view.

Results contain `entities`, `frame`, `entries`, `available_entities`, `frames`,
`source`, `snapshots`, `retained`, `frame_count`, `entry_count`, `dropped` and `queued`.
Each entry contains `entity`, `frame` and `shape`: a line has `kind: "line"`, `from`
and `to`; text has `kind: "text"`, `at` and `text`. Vectors are three-number arrays.
`frames` includes retained empty frames; `available_entities` includes historical
entities with retained entries. The panel keeps its most recent snapshot after
play stops. A closed panel performs no ring scans unless an agent requests one.

During play a refresh runs on the next editor frame. Read again to observe it;
`queued` means this request also asked for the next refresh. The viewport shows
precisely the requested frame's shapes, including while play is paused. Scrubbing
does not rewind the game. Captures (agent screenshots of a pane) use the same
projection as live drawing and draw text entries too: the label is laid out with
the editor's 12 px font and anchored at its left-bottom corner, as in the live
panel (KI-ED-105). Recordings stay in memory; saving them to a file is listed for
the next format batch.

Keyboard: Tab to **Recorded frame**, use Left/Right to scrub; Tab to an **Entity**
row and press Space to select or deselect it. All controls inherit the appearance
scale and named widgets use the current theme.

Example protocol sequence after a test system logs on frames 10–20:

```json
{"method":"editor.debug_overlay","params":{"entity":4294967297,"on":true}}
{"method":"editor.visual_log","params":{"entities":[4294967297],"frame":15}}
{"method":"editor.visual_log","params":{}}
```

Assert exactly one `entries` item with frame 15 and the expected line endpoints;
scrub frame 21 and assert an empty array. Check `frame_count` and `entry_count`
against the configured limits. These are dispatcher and unit-test contracts in
`gameplay_panels`, `visual_log_panel`, `debug_overlay_selected` and framework
`visual_log` tests; no golden image is needed.

## Save and open a recording

`editor.visual_log { save: "<path>" }` writes what the panel shows (the live
snapshot, or an opened recording) to a `.vislog` file: the ring limits, the dropped
count, every retained frame with its lines and texts, and the name (`Name`
component) each recorded entity had in its source world. Despawned entities keep
the name read while they lived. `save` runs after `entities` and `frame` in the
same request are applied and does not change the view; the answer's `saved` is the
path as sent. During play the snapshot is the one copied on the last editor frame:
read once, then save, to include the newest frame.

`editor.visual_log { open: "<path>" }` replaces the view with a saved recording.
It may come with `entities` and `frame`; without `frame` it selects the
recording's newest frame. The recording stays in the view (`source: "file"`,
`file` names the path as sent) until `{ "live": true }` returns to the live log;
live frames recorded meanwhile are not lost. That call drops the opened file's
`frames` and `available_entities`. When the active world has a `VisualLog`, the
same call copies the live log's lists. During play the copy waits for the next
editor frame, so this answer has empty lists and `queued: true`. The edit world
has no `VisualLog` while play is stopped, so both lists stay empty. `open`
cannot be combined with `save` or `live`.

Paths follow the editor's document rule (ADR-7388, which ADR-10532 requires):
relative to the project, or absolute under the project or the temp directory,
never `..`. `save` and `open` do not check the suffix. Use `.vislog` anyway:
that is the suffix `regia upgrade-project` lists, and it does not rewrite those
files. The answer gains `names` (each
`{ entity, name }`), `file` and `saved`; every other field is unchanged, and a
request without `save`, `open` or `live` answers exactly as before.

Example: save frame 15's session, then scrub it again later:

```json
{"method":"editor.visual_log","params":{"entities":[4294967297],"frame":15,"save":"debug/run1.vislog"}}
{"method":"editor.visual_log","params":{"open":"debug/run1.vislog","entities":[4294967297],"frame":15}}
{"method":"editor.visual_log","params":{"live":true}}
```

The second answer's `entries` equal the first's. Entity ids are the recording
session's; use `names` to match them to scene objects in a later session. The
file format is `docs/formats/visual-log.md` (version 1; a newer file is refused,
never misread). The Visual Log tab shows the opened file and a **Back to live log**
button; entity rows show a recorded name after the id. Test contracts:
`visual_log_panel_save_then_open_scrubs_the_live_frame`,
`visual_log_panel_live_drops_the_opened_frames_when_no_live_log_exists` and the
`regia_framework` `visual_log_file` tests.

## Errors

- `invalid_params`: wrong argument type, invalid entity bits, oversized entity
  selection, a negative/non-integer frame, an empty or non-string `save`/`open`,
  a non-boolean `live`, or `open` with `save` or `live`. Fix the parameters; no
  partial edit.
- `path_outside_project`: the `save` or `open` path leads outside the project and
  the temp directory. Use a project-relative path.
- `visual_log_empty`: `save` with no recording (no `VisualLog` in the active world
  yet). Install `VisualLogPlugin` (play-in-editor does), read once, then save.
- `visual_log_io`: the file cannot be read or written, or is not a regular file.
- `visual_log_too_large`: the recording would be, or is, over 256 MiB.
- `visual_log_truncated`, `visual_log_corrupt`: the file is cut off, is not a
  `.vislog`, fails its checksum or has unreadable data.
- `visual_log_unsupported_version`: format version 0, which never existed.
- `visual_log_newer_version`: the file is from a newer editor (format version 2 or
  later). Open it with that editor.
- `visual_log_invalid`: the data breaks the format's rules (frame order, limits,
  entity ids, coordinates, text or name length).

A failed `open` leaves the view as it was; a failed `save` writes no file. The
file-error codes are in `data.code` and `data.reason`.
- `entity_not_found`: selected edit-world entity is absent, or a queued play-world
  entity no longer exists. Select an entity in the active world. The former is an
  `entity_not_found` RPC error with `data.reason`; the latter is a result `reason`.
