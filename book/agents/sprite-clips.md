# Sprite frame clips

A sprite frame clip is a 2D animation made of sprite sheet cells, each shown for its own duration. It
is a `regia_2d::SpriteClip` data asset (`*.data.ron`, the shared data asset envelope, ADR-13636), so the
file the editor writes is the file a game loads.

Registered by `regia_editor::sprite_clip_editor` (editor only). The runtime side is in `regia_2d`:
`SpriteClip` (the asset), `SpriteClipPlayer` (the component) and the `play_sprite_clips` system that
`Sprite2dPlugin` adds.

| Method | Params | Result |
|---|---|---|
| `editor.sprite_clip_edit` | `op?`, `path?`, `sheet?`, `cell_size?`, `offset?`, `spacing?`, `looping?`, `cells?`, `row?`, `first_column?`, `count?`, `column?`, `duration_ms?`, `all?`, `index?`, `to?`, `time_ms?`, `frame?`, `step?`, `playing?`, `entity?` | the clip's state (below), plus `changed`, `written` or `entity` for the op |

## The clip

| Field | Meaning |
|---|---|
| `sheet` | The atlas the frames come from. Empty keeps the sprite's own atlas. |
| `cell_size` | `[width, height]` of one cell in pixels (at least 1 x 1). |
| `offset` | `[x, y]` pixel position of the top-left cell. |
| `spacing` | `[x, y]` gap in pixels between cells. |
| `frames` | In play order. Each frame is a cell (`column`, `row`) and a `duration_ms` (1 to 3 600 000). |
| `looping` | `true` repeats the clip; `false` plays it once and holds the last frame. |
| `fps` | Authored frames per second. `0` (the default, including a file that omits the field) means playback uses each frame's `duration_ms`. |

A cell's rectangle is `[offset.x + column * (cell.w + spacing.x), offset.y + row * (cell.h + spacing.y),
cell.w, cell.h]`. A clip holds at most 4096 frames.

## Ops

`op` defaults to `get`. Passing `path` with any op other than `new` opens that clip first and makes
it the active one. An open clip with unsaved edits stays as edited when it is opened again.

| `op` | Params | Effect | Undo |
|---|---|---|---|
| `get` | `path?` | Returns the active clip's state. | — |
| `new` | `path`, `sheet?`, `cell_size?`, `offset?`, `spacing?`, `looping?` | Starts a clip in memory at `path`; `save` writes it. | not an edit |
| `set` | any of `sheet`, `cell_size`, `offset`, `spacing`, `looping` | Changes the grid and looping. | one step |
| `add_frames` | `cells: [[column, row], ...]`, or `row` + `count` (+ `first_column`, default 0); `duration_ms?` (default 100); `index?` (default: at the end) | Inserts frames. | one step |
| `remove_frames` | `index`, `count?` (default 1) | Removes frames. | one step |
| `move_frame` | `index`, `to` | Moves one frame. | one step |
| `set_frame` | `index` with `duration_ms` and/or `column` + `row`; or `all: true` with `duration_ms` | Retimes or re-points frames. | one step; repeated duration changes of one frame (or of all frames) merge into one |
| `save` | `path?` | Writes the clip atomically. An unedited clip writes nothing (`written: 0`). | — |
| `preview` | `time_ms?`, `frame?`, `step?`, `playing?` | Moves the editor preview: to a time, to a frame's start, or by `step` frames (negative goes back). Wraps when the clip loops and clamps when it does not. | view state, never on the stack |
| `assign` | `entity` | Puts the clip on an entity that has a `Sprite`: adds or replaces its `SpriteClipPlayer` (naming the clip's path and holding a copy) and points the sprite at frame 0 and the clip's sheet. | one step for both changes |

Every edit is all or nothing: if any field in a call is refused, the clip does not change and no undo
step is added. A call that changes nothing returns `changed: false` and adds no step. Undo works
across clips: undoing an edit to a clip that is no longer active changes that clip.

## The answer

```json
{
  "open": true, "path": "anim/hero_walk.data.ron", "dirty": false, "saved": true,
  "sheet": "sprites/hero.atlas.ron", "cell_size": [32, 32], "offset": [0, 0], "spacing": [0, 0],
  "looping": true, "fps": 0, "frame_count": 4, "cycle_ms": 600,
  "frames": [{ "column": 0, "row": 1, "duration_ms": 100, "rect": [0, 32, 32, 32], "start_ms": 0 }],
  "preview": { "time_ms": 250, "playing": false, "frame": 2, "rect": [64, 32, 32, 32], "finished": false },
  "open_clips": ["anim/hero_walk.data.ron"],
  "undo_depth": 3
}
```

`frames` lists every frame (one entry is shown above). `saved` is `false` for a new clip that has never
been written. `finished` is `true` when a clip that plays once has reached its end.

## Example: a walk from one sheet row

```json
{ "method": "editor.sprite_clip_edit", "params": { "op": "new", "path": "anim/hero_walk.data.ron",
  "sheet": "sprites/hero.atlas.ron", "cell_size": [32, 32] } }
{ "method": "editor.sprite_clip_edit", "params": { "op": "add_frames", "row": 1, "count": 4, "duration_ms": 100 } }
{ "method": "editor.sprite_clip_edit", "params": { "op": "set_frame", "index": 2, "duration_ms": 300 } }
{ "method": "editor.sprite_clip_edit", "params": { "op": "preview", "time_ms": 250 } }
{ "method": "editor.sprite_clip_edit", "params": { "op": "save" } }
{ "method": "editor.sprite_clip_edit", "params": { "op": "assign", "entity": 4294967301 } }
```

The preview at 250 ms shows frame 2 (frames start at 0, 100, 200 and 500 ms). After `assign`, the
entity plays the walk in the game: `SpriteClipPlayer` loads the clip from its path, and
`play_sprite_clips` sets the sprite's source rectangle each frame from the total time played. The
frame depends only on total time, not on how time was split into frames.

## Errors

Clip refusals are `invalid_params` (`-32602`) with `data.reason`; `sprite_clip_entity_not_found` is
`not_found` (`-32001`). A parameter of the wrong JSON type (a string index, a fractional duration, a
negative number) is `invalid_params` without a `sprite_clip_` reason.

| `data.reason` | When |
|---|---|
| `sprite_clip_no_project` | No project is open. |
| `sprite_clip_bad_path` | `path` is not a relative `.data.ron` path inside the project. |
| `sprite_clip_io_failed` | The file could not be read or written. |
| `sprite_clip_parse_failed` | The file is not a readable data asset. |
| `sprite_clip_wrong_type` | The file holds another data asset type. |
| `sprite_clip_exists` | `new` names a file that exists or a clip that is open. Open it instead. |
| `sprite_clip_no_clip` | No clip is active. Pass `path`. |
| `sprite_clip_bad_op` | `op` is not one of the ops above. |
| `sprite_clip_bad_value` | A zero cell size, a duration outside 1 to 3 600 000 ms, or a clip that does not validate on save. |
| `sprite_clip_bad_index` | A frame index past the end. |
| `sprite_clip_too_many_frames` | The clip would hold more than 4096 frames. |
| `sprite_clip_empty` | `preview` on a clip with no frames. |
| `sprite_clip_entity_not_found` | `assign` names an entity that does not exist. |
| `sprite_clip_not_a_sprite` | `assign` names an entity without a `Sprite`. Add one first. |
| `sprite_clip_assign_failed` | The player or sprite component type is not registered. |
| `sprite_clip_serialize_failed` | The clip could not be written as RON. |

## In code

```rust,wrap
# use regia::prelude::*;
# let mut commands: Commands = todo!();
use regia::two_d::{ClipFrame, SpriteClip, SpriteClipPlayer};

// Load by path (hot-reloads when the file changes) ...
commands.spawn(SpriteClipPlayer::from_path("anim/hero_walk.data.ron"));
// ... or build the clip in code.
let clip = SpriteClip {
    cell_width: 32,
    cell_height: 32,
    frames: vec![ClipFrame::new(0, 1, 100), ClipFrame::new(1, 1, 100)],
    ..SpriteClip::default()
};
commands.spawn(SpriteClipPlayer::new(clip));
```

`SpriteClipPlayer` requires a `Sprite`, so spawning it alone adds a default one. Its `playing` field
pauses and resumes; `seek_ns`, `seek_frame` and `restart` move it; `frame_index`, `source_rect` and
`finished` read it.

## Editor panel

Open the **Sprite Clip** panel (`Panel::SpriteClip`, id `sprite_clip`) from **Window ▸ Sprite Clip**,
the Command Palette (`window.open_sprite_clip`), or by double-clicking any `.data.ron` file whose data
asset header declares `regia_2d::frame_clip::SpriteClip` in the Content Browser (`editor.open_asset`
sniffs `.data.ron` headers and opens sprite clips in **Sprite Clip** while other data assets still open
in the generic Data Asset editor, ADR-13688).

The panel edits the same `SpriteClipEditor` state as `editor.sprite_clip_edit`:

- **File and settings bar:** open, create, switch between open clips, save (atomic write), assign the
  active clip to the selected `Sprite` entity in one undo step, and edit `sheet` (an image path or
  `.atlas.ron`, decoded once and cached with nearest filtering), cell size, offset, spacing and looping.
- **Preview pane:** shows the active frame (cropped sheet texels when loaded, or a themed cell card
  when no image is loaded), playback transport (`|<`, `<`, **Play**/**Pause**, `>`, `>|`) and a frame /
  cycle-time readout. Playback ticks once per frame while visible and stays off the undo stack.
- **Sheet grid picker:** virtualized 2D grid over the sheet's cells (reusing the cell size, offset and
  spacing grid math). Click any cell to append it as a frame, or use **Add row** (`Row`, `From col`,
  `Count`, `New frame ms`) to append a consecutive row in one undo step.
- **Frame strip:** virtualized horizontal strip (bounded work even at 4096 frames). Click a chip to
  select and seek, drag a chip onto another to reorder (`ClipChange::Move`, one undo step), or use
  **Move frame left**, **Move frame right**, **Remove**, per-frame **Duration (ms)** and **Set all**.
- **Proportional duration timeline:** virtualized horizontal timeline where each block's width is
  proportional to its `duration_ms` and the vertical playhead tracks `preview.time_ms`. Drag a block's
  right-edge handle to retime it; consecutive drag updates coalesce into a single undo step.
- **Autosave and Save All:** open clips with unsaved changes are registered with the editor's document
  autosave (`kind: "sprite_clip"`) and appear in the **Save All** dialog (`editor.save_all`).

### Keyboard map

When the pointer is over the **Sprite Clip** panel (or its frame strip / timeline has focus) and no
text field has keyboard focus:

| Key | Action | Undo |
|---|---|---|
| `Left` / `Right` | Select previous / next frame and seek preview | View state (none) |
| `Shift+Left` / `Shift+Right` | Move selected frame left / right | One undo step |
| `+` or `=` / `-` | Increase / decrease selected frame duration by 10 ms | Coalesced undo step |
| `Shift++` or `Shift+=` / `Shift+-` | Increase / decrease selected frame duration by 50 ms | Coalesced undo step |
| `Space` | Toggle preview play / pause | View state (none) |
| `Home` / `End` | Seek preview and selection to first / last frame | View state (none) |
| `Delete` / `Backspace` | Remove selected frame | One undo step |

Every interactive control in the panel (sheet grid cells, frame strip chips, timeline blocks and
retime handles, transport glyph buttons, drag values and text fields) carries an AccessKit accessible
name, uses theme tokens from `ThemeTokens` with `tr!` localization keys, and scales with
`appearance.ui_scale`.
