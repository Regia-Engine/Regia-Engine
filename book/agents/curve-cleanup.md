# Curve clean-up, retime box and curve views

The shared curve editor (the Clip panel, Sequence Curves and Inspector curve fields) has two menus
next to **Key options** (ADR-13589):

- **Clean up** runs a tool on a range of keys. **Shift+click** a second key on the canvas to pick the
  range from the selected key, or type **First key** and **Last key**. **Select all keys** picks every key
  and **Clear key range** drops the range (a tool then runs on every key). The tools are:
  - **Bake** resamples the range at **Keys per second**.
  - **Reduce keys** removes keys while the curve stays within **Tolerance** (value units) of the original.
  - **Smooth** runs one 1-2-1 pass over the interior values.
  - **Fix rotation flips** unwraps jumps larger than half of **Period** (360 for degrees).
  - **Remove redundant keys** drops keys that do not change the curve.

  Each tool is one undo entry, and the menu shows the key count before and after (for example
  `Reduce keys: 120 → 31 keys`). A tool that changes nothing adds no undo entry.
- The **retime box** frames the key range on the canvas. Drag an edge to move the first or last key in
  time, drag the top or bottom edge to scale the values, or drag the inside to move the range. The keys
  never pass a neighbor outside the range. **Start**, **End**, **Low** and **High** in the Clean up menu
  set the same box with the keyboard. One drag is one undo entry.
- **View** picks the layout of the curves: **Overlay** draws every curve on one value axis, **Stacked**
  gives each visible curve its own band, and **Normalized** scales each curve into 0 to 1. Editing in a
  stacked or normalized view still writes real values. **Ghost of the curve before edits** draws a dashed
  copy of the edited curve as it was when the ghost was taken; **Take a new ghost** retakes it. The
  layout and the ghost are view state: they never add an undo entry or dirty a document.

Every control is keyboard reachable with an accessible name, and the labels follow the editor's
language and UI scale.

## Agent methods

| Method | What it does |
|---|---|
| `editor.curve_cleanup` | Runs one tool, or a retime, on one curve of the Clip panel or Sequence Curves |
| `editor.curve_view` | Also takes `layout` and `ghost` (see [Animation editor](animation-editor.md#live-parameters-the-recorder-and-the-clip-preview)) |

`editor.curve_cleanup { panel, curve, tool, first?, last?, rate?, tolerance?, period?, start?, end?,
from_low?, from_high?, low?, high? }`:

- `panel` is `anim_clip` (the open clip) or `seq_curve`, and `curve` is a key from `editor.curve_view`
  (`curve:<name>`, `property:<path>`, `track:<index>:<component>`). A `seq_curve` call makes that curve
  the panel's edited curve.
- `tool` is `bake`, `reduce`, `smooth`, `fix_flips`, `remove_redundant` or `retime`.
- `first` and `last` are key indices (from 0, in time order); omit both for every key. `retime` needs
  both, plus `start` and `end`, the new times of keys `first` and `last`. To scale the values too, pass
  `from_low`, `from_high`, `low` and `high`: `from_low` maps to `low` and `from_high` to `high`.
- `rate` (bake, default 30), `tolerance` (reduce, default 0.01) and `period` (fix_flips, default 360)
  set the tool's parameter.

```json
{"method": "editor.curve_cleanup", "params": {"panel": "anim_clip", "curve": "curve:Lean", "tool": "reduce", "tolerance": 0.05}}
{"method": "editor.curve_cleanup", "params": {"panel": "seq_curve", "curve": "track:1:0", "tool": "retime", "first": 2, "last": 5, "start": 1.0, "end": 2.5}}
{"method": "editor.curve_view", "params": {"panel": "seq_curve", "layout": "stacked", "ghost": true}}
```

`editor.curve_cleanup` returns `{ panel, curve, tool, before, after, first, last, changed }`: the key
count before and after, the span's key indices after the edit, and whether the curve changed. The
call is one entry on the undo stack (`editor.undo` restores the keys); none when `changed` is false.
`editor.curve_view` returns its list plus `layout` and `ghost`.

**Error codes** (in `error.data.code`):

| Code | When |
|---|---|
| `unknown_curve` | `curve` is not a key the panel lists |
| `curve_cleanup_locked` | The curve is locked in the panel's curve list |
| `curve_cleanup_bad_param` | An unknown tool, a rate outside (0, 1000], a negative tolerance, a period that is not positive, a non-numeric parameter, or a retime without `start` and `end` or with only some of the value range |
| `curve_cleanup_bad_span` | `first` without `last` (or the reverse), a range outside the curve or with `first` after `last`, or a curve with fewer than two keys |
| `curve_cleanup_too_many_keys` | A bake would write more than 100000 keys |
| `curve_cleanup_overlap` | A retime whose end is not after its start, or that would reach a key outside the range |
| `seq_curve_no_player` | `panel: "seq_curve"` with no sequence player in the edit world |
| `curve_view_bad_layout` | `editor.curve_view` with a layout other than `overlay`, `stacked` or `normalized` |
