# Editor radial menu, field fill-down and effect mesh drops

These editor workflows use transient controls and existing content fields. They add no file format.

## Radial context menu (P-031)

`editor.radial_menu` accepts `op`: `state` (default), `open`, `hold_start`, `hold_release`, `step`,
`point`, `confirm`, `cancel`, `set_favorites`, `reset_favorites`. `step` takes an integer `delta` in
-12..=12; it skips disabled actions. `point` takes normalized `x`, `y` in -1..=1 (positive y points
upward). `hold_start` takes an optional `trigger` (`"key"` default, or `"mouse"`); `hold_release`
confirms the highlighted enabled sector or cancels cleanly if in the dead zone or on a disabled
sector. `set_favorites` takes `favorites`, an array of 2..=12 distinct command ids stored in the
`radial_menu.favorites` preference (off the undo stack); `reset_favorites` restores the six
defaults. The result reports `open`, `selected` sector index or null, `mode` (`"toggle"` or
`"hold"`), `trigger` (`"toggle"`, `"key"`, or `"mouse"`), `favorites`, and `entries` with `label`,
`path`, `command_id` and `enabled` state. Confirming returns the existing command's `result`. The
default wheel contains Undo, Redo, Duplicate, Delete, Copy and Frame selection. Enablement is
refreshed before every input, so a stale selection cannot execute a disabled action.

```json
{"method":"editor.radial_menu","params":{"op":"open"}}
{"method":"editor.radial_menu","params":{"op":"hold_start","trigger":"key"}}
{"method":"editor.radial_menu","params":{"op":"point","x":0.0,"y":1.0}}
{"method":"editor.radial_menu","params":{"op":"hold_release"}}
{"method":"editor.radial_menu","params":{"op":"set_favorites","favorites":["view.toggle_grid","edit.undo","view.frame_selection"]}}
{"method":"editor.radial_menu","params":{"op":"step","delta":1}}
{"method":"editor.radial_menu","params":{"op":"confirm"}}
```

Bindings and accessibility: holding `view.radial_menu` (default `` ` ``, rebindable in Keymap /
`editor.keymap_bind`) or the configured mouse button (`radial_menu.mouse_button`: `none`, `middle`,
`extra1`, `extra2`, `secondary`) opens the wheel in hold/release-to-confirm mode; Escape while held
cancels until released. A press with Ctrl/Cmd or Alt that the binding does not name belongs to another shortcut on the same key (Ctrl+`` ` `` steps the gizmo reference space) and does not open the wheel; with `keymap.physical_keys` on, the hold matches the key's position. Shift+F10 or running `view.radial_menu` from the Command Palette opens in
keyboard toggle mode: arrow keys and Tab/Shift+Tab step and move keyboard focus (for screen readers
and the keyboard focus ring); Enter or Space confirms; Escape cancels. Pointer movement highlights a
sector; a primary click in that sector or on its button confirms; clicking the center dead zone or
outside cancels. Opening, pointing, cancelling and changing preferences do not touch history. The
shell scales the menu with `appearance.ui_scale` and uses the active theme's tokens. Invalid
operations, triggers, favorites, vectors or step values return JSON-RPC invalid params with
`data.reason` `radial_menu_invalid`. Command failures use `radial_menu_command_failed` and retain
the existing operation's message.

## Numeric field fill-down (P-127)

Shift-drag a scalar numeric field label (top-level or nested struct) downward or upward to another
numeric label in a single-entity or multi-entity component Inspector (a live theme-token highlight
marks the spanned rows), or expand **Fill down numeric fields**. Non-numeric labels never start a
fill drag. Drag a **Fill handle** to another handle to copy the source through the compatible
numeric fields in that range. Keyboard users choose **From** and **Through** with Tab and the
combo-box arrow keys, then activate **Apply fill down** with Enter/Space. The controls expose
accessible spoken names and use theme text, surfaces, selection and disabled-state tokens.
Incompatible numeric types in a UI range are skipped; protected or out-of-range matching fields
reject the entire edit. Ranges retain field names when conditions change; a hidden source or target
disables Apply until a visible range is chosen.

`editor.field_fill_down` takes either `entity` (entity bits) or `entities` (1..=128 distinct entity
bits, where the first entity supplies the source value; the Inspector's Shift-drag uses the primary entity it displays), plus `component` name/type path, `source`
and `targets`:

```json
{"method":"editor.field_fill_down","params":{"entity":42,"component":"PointLight","source":"intensity","targets":["radius"]}}
{"method":"editor.field_fill_down","params":{"entities":[42,43],"component":"PointLight","source":"intensity","targets":["radius"]}}
```

Source and targets may be top-level or dotted nested struct numeric field paths of the same concrete
type. Targets must be 1..=128 distinct names and exclude the source. Hidden/read-only fields (or
ancestors), disabled edit conditions, non-finite sources and values outside target `@Range`s are
refused on every entity before any write. One commit is one undo step and uses the existing
prefab-override writer. Result: `filled` and `undo_depth`. Error `data.reason`: `fill_down_invalid`;
the message identifies the rejected field or parameter. Use `editor.undo` / `editor.redo` for the
shared history.

## Effect mesh assignment (P-176)

Open an effect with `editor.vfx_open`. Drag a Content Browser `.gltf` / `.glb` onto its **Mesh asset**
field, or Tab to the field, type the project-relative path, and activate **Assign mesh**.
The renderer switches to mesh mode and uses the existing `render.mesh` field. Every visible model
part contributes geometry to the registered preview mesh; collision-only parts are excluded.
The panel preview and `editor.vfx_preview` use that geometry, including after save and reopen.

```json
{"method":"editor.vfx_edit","params":{"op":"assign_mesh","emitter":0,"path":"assets/shard.glb"}}
{"method":"editor.vfx_preview","params":{"time":0.1,"width":160,"height":120,"png":true}}
```

**Clear mesh** (agent `editor.vfx_edit {op: "clear_mesh", emitter: 0}`) restores the built-in mesh without changing the render mode, as one undo step. Reassigning the same path refreshes preview geometry without adding history.

`editor.vfx_state` now includes `emitters[].mesh` (path or null). Assignment is one undo step;
`editor.vfx_edit` save/undo/redo operate as usual. Paths must stay inside the project, including
symlinks. Non-mesh/unloadable/empty geometry returns `vfx_editor_bad_value`; unsafe paths return
`vfx_editor_bad_path`. No effect open returns `vfx_editor_no_effect`, no project returns
`vfx_editor_no_project`. Existing preview and file errors are documented in [VFX](vfx.md).

Acceptance: `cargo test -p regia_editor --test parity_nice` exercises the real dispatcher,
keyboard input, atomic refusal and undo; headless captures are evidence images, never goldens.
