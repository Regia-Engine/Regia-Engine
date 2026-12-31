# Keyboard layouts, mouse shortcuts and object jump

ADR-16754. Code: `regia_editor::letter_keys` (letter positions and labels), `mouse_shortcuts`, `object_jump`,
`editor_keymap` (the file). The rest of the keymap is in
[Editor preferences, keymap, layout and project settings](editor-preferences.md), and the macro recorder's Delete
option and save dialog are in [Editor command macros](macros.md).

| Method | Params | Result |
|---|---|---|
| `editor.keyboard_labels` | none | `{ layout, source, letter_positions, physical_keys, labels }` |
| `editor.goto_object` | `reference`, `frame?` | `{ entity, name, framed }` |
| `editor.keymap_bind` | `bindings?`, `mouse?`, `scope?` | the `editor.keymap_get` result plus `moved` |
| `editor.keymap_match` | `press`, `position?`, `physical?`, `letter_positions?`, `os?` | `{ physical_keys, letter_positions, recorded, label, fires }` |

## Letters on AZERTY, QWERTZ and Dvorak

A letter shortcut without Ctrl or Cmd fires at the position the letter has on a US keyboard. The camera's W/A/S/D and
the gizmo's Q/W/E/R stay under the same fingers on every layout: on AZERTY the flight keys are the ones printed
Z, Q, S and D. This covers every panel, also keys that are not in the keymap. Text typed into a field does not change.

Menus, tooltips, the palette and the Keymap tab show the letter the user's layout prints at that position, so the
command bound to `Q` reads `A` on AZERTY. The keymap file and every agent method use US key names on every layout.

| Shortcut | Goes by |
|---|---|
| a letter, with or without Shift or Alt | the key's position |
| Ctrl or Cmd with a letter (undo, copy, save) | the printed letter, as in other applications |
| any shortcut with `keymap.physical_keys` on | the key's position |

| Key | Kind | Default | Does |
|---|---|---|---|
| `keymap.letter_positions` | bool (advanced) | true | letter shortcuts without Ctrl or Cmd match the key's position; off, they match the printed letter |

A layout that prints no Latin letter at a position (Cyrillic, Greek) shows the US name there. The layout is read when
the window opens and when it gains focus.

`editor.keyboard_labels` reports it. `source` is `os` (the system's layout table), `presses` (no table: letters seen
in key presses so far) or `none`. `labels` maps a US key name to the printed key when it is known.

```json
{"method": "editor.keyboard_labels", "params": {}}
{"method": "editor.keymap_match", "params": {"press": "A", "position": "Q", "letter_positions": true}}
```

The second call asks what the key printed A does on AZERTY; `recorded` is `Q` and `fires` lists the commands bound to Q.

## Mouse shortcuts

A command can have one mouse shortcut beside its key: the middle, back or forward button, with Ctrl (Cmd), Alt and
Shift in any combination. It is written `MouseMiddle`, `MouseBack` or `MouseForward`, for example `Ctrl+MouseBack`.
Set it with **Set…** in Preferences ▸ Keymap or F2 in the palette: click the button instead of pressing a key.

- The left and right buttons are not accepted: they select and open menus. Pressing one while the editor waits for a
  shortcut cancels, as Escape does.
- The middle button fires on a click. A middle drag still pans.
- A command that acts while its key is held (the flight keys) takes no mouse button: `shortcut_held_command`.
- A mouse shortcut has a scope like a key does, and moves when another command in that scope takes it.
- The back and forward buttons keep their built-in use in the Content Browser unless a command there claims them.
- `radial_menu.mouse_button` is a separate setting. Do not give the radial menu and a command the same button.

`editor.keymap_get` gives each command `mouse` and `mouse_scope` (null when it has none).

```json
{"method": "editor.keymap_bind", "params": {"mouse": {"view.toggle_grid": "Ctrl+MouseBack"}}}
{"method": "editor.keymap_bind", "params": {"mouse": {"view.toggle_grid": null}}}
```

A saved shortcut, key or mouse, wins over every built-in one with the same chord. It is stored even when it equals the
command's own default, so it stays put when a later version of the editor changes that default.

The keymap file is version 2 (`docs/formats/editor-keymap-ron.md`). A version 1 file loads as is and is written as
version 2 on the next save. An editor that only knows version 1 leaves a version 2 file untouched and uses the built-in
shortcuts.

## Jump to an object from the palette

Paste an object's reference into the command palette (Ctrl+Shift+P). A row with the object's name appears above the
commands, and Enter selects the object and frames it in the main viewport. These are references:

| Form | Example |
|---|---|
| guid | `0f9b8c1e-52a4-4a59-9d0c-6f2f6d1f3a77` |
| link | `regia://entity/0f9b8c1e-52a4-4a59-9d0c-6f2f6d1f3a77`, also inside other text |
| Outliner path | `/House/Lamp` |
| entity id | `4294967298` or `0x100000002`, when a scene object has that id |

Quotes, backticks and angle brackets around the reference are ignored. A guid or link that no object has gives a row
that says so. Copy a link with **Copy link** in the Outliner's row menu, or with
`editor.entity_reference_copy { entity, form: "link" }`.

`editor.goto_object` does the same without the palette. `frame: false` selects and leaves the camera alone.
`editor.command { query }` reports what the text refers to as `object: { entity, name }`, or null.

```json
{"method": "editor.goto_object", "params": {"reference": "/House/Lamp", "frame": false}}
```

## Errors

| Code | Meaning |
|---|---|
| `reference_malformed` | (`editor.goto_object`) the text is not a guid, link, path or entity id |
| `reference_not_found` | (`editor.goto_object`) no scene object has this reference |
| `shortcut_held_command` | (`editor.keymap_bind`, `editor.command`) the command acts while its key is held, so it takes no mouse button |
| `bad_binding` | (`editor.keymap_bind`, `editor.command`) the text is not a key chord or a mouse shortcut |
| `unknown_command` | (`editor.keymap_bind`) no command has this id |
| `bad_mouse`, `held_command` | (problem kinds of `editor.keymap_get` and `editor.keymap_import`) a mouse entry of a file was dropped for one of these reasons |
