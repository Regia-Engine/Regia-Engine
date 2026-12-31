# Undo and redo in the editor

Every edit the editor makes, from a panel or an agent, is one entry on one shared undo stack. These
calls let an agent make the structural edits the outliner and inspector make, read the stack, and
step it. Each call below is one undo entry: an agent edit never merges into the edit before or
after it, unless it is inside an explicit transaction. See [shared history and recovery](undo.md)
for the history panel, touched details, jump-to navigation and transaction methods.

| Method | What it does |
|---|---|
| `editor.history {}` | `{ undo, redo, undo_depth, redo_depth, dirty, cap, remapped, entries, index, transaction }`: `undo` and `redo` list what each step would do, next first ("Transform gizmo", "Set PointLight.intensity", "Delete 2 entities"); `entries` carries `{ entry, index, description, applied, documents, touched, author, utc_unix_ms }` where `author` is `{ kind: "user" \| "agent" \| "collaborator" \| "tool", client?, session?, turn?, participant? }`; `dirty` is whether the level differs from its last save; `cap` is the history limit (500); `remapped` counts entity ids that an undo or redo changed. Read only. |
| `editor.spawn { name?, translation?, rotation?, scale?, parent? }` | Creates an entity in the open level (default name "New entity", at the origin, a root). With `parent`, the create and the parenting are one entry. Returns `{ entity, guid, name, parent, undoable }`. |
| `editor.delete { entities?, clear_references? }` | Deletes entities with their subtrees as one entry (`entities` absent = the selection). The result lists `referrers` (entity fields elsewhere that pointed at them) and `cleared`; `clear_references: true` clears those fields in the same entry. Undo brings them back with the same guids, components, level, parent and place among their siblings. Deleted entities leave the selection. An empty list is `F0002` with `data.hierarchy_error` `hierarchy_no_entities`. |
| `editor.reparent { entity, parent? }` | Moves an entity under `parent`, or to the root when `parent` is absent or `null`, as one entry. It is the outliner's move ([hierarchy drag and drop](editor-hierarchy.md)): `entities` moves several at once and the world pose is kept unless `keep_world: false`. A cycle or the current parent is an `invalid_params` error (`data.reparent_error`), with no entry. |
| `editor.duplicate { entity }` | Copies the subtree with fresh guids, 1 m along +x, under the same parent. Returns the copy's root as `entity`. `entities` (or the selection) and `offset` duplicate several at once ([Outliner hierarchy edits](hierarchy.md)); the copies become the selection. |
| `editor.add_component { entity, component, value? }` | Adds a reflected component: its default, or `value` in the JSON form `scene.get_entity` returns, with every field. If the entity already has it, the call is an error: use `editor.set_property`. |
| `editor.remove_component { entity, component }` | Removes a component; undo restores its value. |
| `editor.undo { scope? }` / `editor.redo { scope? }` | Step the stack (`scope` `"all"`, the default: the newest entry; `"focused"`: what Ctrl+Z steps, see [Command safety](command-safety.md)): `{ undone \| redone, remaining, description, dirty, refused, error }`. `description` is what was undone or redone. `refused` is `null`, `"pointer_held"` when the step was refused because a mouse button is held in the editor window (see below), or `"step_failed"` when the entry's step could not run (today: a cross-map tile remap whose external map files cannot be read or replaced); then `undone` / `redone` is false and the stack is unchanged, and `error` carries the reason for `"step_failed"` (else `null`). |

`editor.set_transform` and `editor.set_property` (on the [editor surface](editor.md) page) are
one entry per call too.

## Ids across undo

Undoing a delete, or redoing a create, spawns the entities again: same guids, new entity ids.
The editor maps the old ids to the new ones, so the ids an agent already holds keep working in
every `editor.*` call that takes an entity, and the undo entries recorded before the delete keep
reaching the entity. Results always report the current id. Hosted scene-edit calls also follow
this map in the edit world. Scene read calls and runtime/play worlds use current ids: after an
undo, look the entity up again with `scene.query_entities` before making those calls.

## Authored history entries

Every retained entry on `editor.history` carries:

- `author`: `{ kind, client?, session?, turn?, participant? }`, where `kind` is `"user"` for local
  editor UI edits, `"agent"` for hosted sessions (with `client`, `session`, and `turn` while a turn
  is open) or external agent clients, `"collaborator"` (with `participant`) for remote co-editing
  edits, and `"tool"` (with `client`) for out-of-process scoped tools.
- `utc_unix_ms`: creation time in UTC Unix milliseconds.

The Undo History panel shows an author column ("You", the agent's configured name, a collaborator's
display name, or tool name) and UTC timestamp beside every row. Because the undo stack lives in
memory, entries do not persist across editor restarts; for durable multi-document checkpoints, use
[History markers](history-markers.md).

## Dirty and saved

`dirty` compares the current state with the saved one, not the number of entries. Undoing back
to the last save makes the level clean again. Redoing past it, or editing after undoing below it,
makes it dirty. A level restored from an autosave stays dirty until it is saved.

## Errors

| Code | When |
|---|---|
| `F0002` (`invalid_params`) | A missing or malformed parameter; an empty `entities`; a reparent cycle; `editor.add_component` on an entity that already has the component, or a `value` missing a field. A `dry_run` or `keep_world` on `editor.reparent` that is not a JSON boolean is not this error: `dry_run` counts as false and `keep_world` counts as true. |
| `F0003` (`not_found`) | The entity does not exist (an undo may have removed it), the component type is not registered, or the entity lacks the component to remove. |
| `F0001` (`internal`) | The spawn or insert did not take effect (see `logs.read`). |

## Example: build, check, undo everything

```console
$ BASE=$(regia agent call editor.spawn '{"name":"Base"}' | jq .entity)
$ ROCK=$(regia agent call editor.spawn "{\"name\":\"Rock\",\"parent\":$BASE,\"translation\":[1,0,0]}" | jq .entity)
$ regia agent call editor.add_component "{\"entity\":$ROCK,\"component\":\"PointLight\"}"
$ regia agent call editor.delete "{\"entities\":[$BASE]}"
$ regia agent call editor.history
$ regia agent call editor.undo        # Base and Rock are back, under the same ids
$ regia agent call editor.set_transform "{\"entity\":$ROCK,\"translation\":[2,0,0]}"
```

## In the editor

Ctrl+Z undoes, and Ctrl+Shift+Z or Ctrl+Y redoes (Cmd on macOS). In a document editor
(a graph, a sequence, a camera asset) they step the newest edit of the open document, also when
other edits were made after it; in every other panel they step the newest edit. While a text field
has focus they step the field's own typing, and while the game is playing they do nothing. The Edit
menu shows the next step's description. A gizmo drag, a slider scrub or a node drag is one entry.
The entry ends when the mouse button is released, so two drags are two entries.

While a mouse button is held (a drag or scrub in progress), undo and redo are refused: Ctrl+Z,
Ctrl+Y, the Edit menu, the palette and `editor.undo` / `editor.redo` leave the stack as it is, and
a notice says to release the button. After the release the same key undoes the whole drag.

A step that runs shows a toast naming the entry ("Undid Set Transform.translation", "Redid …"),
the same text the Edit menu showed, and writes an `INFO` log line (`undo: <entry>` or
`redo: <entry>`, target `regia_editor`) that `logs.read` returns. The palette's Edit ▸ Undo and
Edit ▸ Redo rows report the same text. `editor.menu_invoke` with `Edit/Undo` or `Edit/Redo`
answers `{ undone | redone, refused }` with the same `refused` values.

A step that cannot run (`step_failed`) changes nothing, leaves the history as it is and shows a
toast naming the reason ("Undo failed: …"); the entry can be stepped again once the cause is gone.

| Refusal | When |
|---|---|
| `pointer_held` | A mouse button is held in the editor window; release it and step again. Not an error: the call succeeds with `undone` / `redone` false. |
| `step_failed` | The entry's step could not run: it replaces files on disk (a cross-map tile remap) and a file could not be read or replaced. Nothing changed, the entry stays where it was, and `error` names the file. Not an error: the call succeeds with `undone` / `redone` false. |

## Asset panels on the shared stack

The asset panels' edits are entries on the same stack (P-322, ADR-8365): curve, chooser and data
tables, the car, trailer and aircraft in Vehicle Tuning, the Theme panel's draft, the UI Animation
editor's library and the UI designer's documents. `editor.undo` and Ctrl+Z step them like scene
edits. Each panel's own Undo button steps the newest edit of the document that panel has open, also
when other edits were made after it. The panel's method steps the same stack, but only when the
next step is an edit of that document (otherwise it answers its nothing-to-undo error):
`editor.theme_panel_set { history: "undo" }`, `editor.ui_anim_edit { op: "undo" }`,
`editor.ui_designer_edit { op: "undo" }` and `editor.vehicle_tuning_undo { asset: "trailer" }`
(or `"aircraft"`); each answers with the state after the step, and while a transaction is open
they are refused with `transaction_active`, like `editor.undo`. The car's
`editor.vehicle_tuning_undo` and `editor.tables_panel_undo` step the shared stack whatever its next
step is. A discrete edit is one entry;
a drag is one entry however many frames it runs (the UI designer's drag of a field on several
selected nodes included). The panels' `undo` / `undo_depth` counts are the shared stack's.

A panel edit joins the stack at the next request boundary (before the next agent request, and at
the start of every frame), so the next `editor.history` lists it. The entries of a theme draft, UI
animation library, UI document, material graph tab or VFX effect that is no longer open leave the
stack at the next request boundary, so `editor.undo` never spends a step on a closed document; a
table, car, trailer or aircraft entry opens its file again as it was left.


<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.redo
editor.remove_component {"entity": 4294967301, "component": "<component>"}
```
