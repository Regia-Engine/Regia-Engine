# Filter chips (`editor.content_chips`)

A filter chip is a saved Content Browser search with a name and a color (ADR-12785). Your chips sit in a "My chips"
row beside the built-in Filter chips and combine with them the same way a typed search does: a chip's query is
added to the filter's words.

- **Click** a chip to turn it on or off.
- **Ctrl+click** (Cmd+click on macOS) turns that chip on alone: every other filter chip and your other chips go off.
- **Save a chip:** Filter ▸ *Save search as chip*: name it, pick a color (a theme token: `signal`, `warn`, `error`, `strong`
  or `muted`, so a theme change recolors it) and press **Save chip**. The query is the current filter: the typed
  search plus the chips that are on. Saving under an existing name replaces that chip.
- **Keyboard:** the Filter menu lists your chips as check boxes (on/off), each with **Only** (solo) and a delete
  button.

Chips are per user: they live in the editor preferences under `content.filter_chips` (category "Content Browser"),
not in the project, so they follow you between projects. At most 20 chips; a name is 1 to 48 characters and a query
1 to 120, without control characters. Turning chips on and off is view state, not an undo step.

## `editor.content_chips`

Mutating (permission `assets`). Params:

- `action`: `list` (default), `save`, `delete`, `toggle` or `solo`;
- `name`: the chip (required except for `list`);
- `query`: the search text (required for `save`), in the [asset browser](editor-asset-browser.md) syntax, such as
  `type:mesh rock` or `is:unused`;
- `color`: a color token for `save` (default `signal`).

```json
{ "method": "editor.content_chips", "params": { "action": "save", "name": "Meshes", "query": "type:mesh", "color": "warn" } }
{ "method": "editor.content_chips", "params": { "action": "toggle", "name": "Meshes" } }
{ "method": "editor.content_chips", "params": { "action": "solo", "name": "Meshes" } }
```

Returns `chips[]` (`{ name, query, color, on }`), `words` (the filter's words after the action, as in
`editor.content_filter`) and `max` (20).

Errors (`data.code`): `chip_not_found` (no chip with that name), `chip_bad_name`, `chip_bad_query`,
`chip_bad_color`, `chip_too_many`, `chip_write_failed` (the preference could not be written).

## Verify

`cargo test -p regia_editor --test content_unused filter_chips_save_toggle_solo_and_persist`;
`cargo test -p regia_editor --lib content_chips`.
