# Command safety

An editor command is done completely or not at all. This page says what a failed call leaves
behind, which calls a read-only project refuses, which history undo steps, and how to paste a
chosen part of one entity onto others.

## A call that fails changes nothing

When a method panics, or answers an error after it already made undoable edits, the editor reverts
those edits before it answers. The undo history, the redo steps and the selection are as they were.
A panic answers `F0001` with `data.reason` `command_panicked`; its text and backtrace are in
`logs.read`. The editor keeps running and the next call works as usual.

```json
{"error":{"code":-32603,"message":"editor.spawn: ...","data":{"code":"F0001","reason":"command_panicked"}}}
```

This also holds for a step of `macro.run`, an extension's action, and a command from the palette or
a menu. A method that edits several entities checks all of them first: one bad entity refuses the
whole call. Files a method wrote and state it changed outside the undo history are not reverted by
this; each method's page says what it writes.

An undo or redo step that fails leaves its entry in the history and answers `refused:
"step_failed"` ([Undo and redo](undo-redo.md)).

## Read-only projects

A project that another editor holds is open read-only ([Guarded project save](guarded-project-save.md)).
Every call that would change it answers `project_read_only` with the holder, before any change.
`editor.undo` and `editor.redo` are refused too. Calls that read, open, select, show, play or cancel
something still work, and so do view commands such as `editor.command { id: "view.frame_selection" }`.
An edit made by hand in a panel is taken back in the same frame, with a notice naming the holder.

Read `editor.project_lock` first when you do not know whether the project can be written.

## Undo in the focused editor

All edits are on one history. `editor.undo {}` steps its newest entry, whatever it belongs to. With
`scope: "focused"` it does what Ctrl+Z does:

| Focus | What is stepped |
|---|---|
| A graph, sequence, camera or other document editor | The newest edit of the document that editor has open, also when newer edits of other documents exist. With none left nothing is stepped: `undone` is false |
| Any other panel | The newest edit of the whole history |

```json
{"method":"editor.undo","params":{"scope":"focused"}}
{"method":"editor.redo","params":{"scope":"focused"}}
```

In the window, Ctrl+Z in a text field undoes the typing. A panel's own Undo button steps the
document of that panel.

## Typing is a step of its own

Text a person is still typing in the Inspector's name field or in an Outliner rename is stored as
its own undo step before a write call runs. After the call, `editor.history` lists the call first
and the rename under it. Other fields store their text when the focus leaves them.

## Paste attributes by category

`editor.copy_attributes` remembers the components of one entity, and `editor.paste_attributes`
applies the chosen categories to others, in one undo step.

```json
{"method":"editor.copy_attributes","params":{"entity":4294967296}}
{"method":"editor.paste_attributes","params":{"entities":[4294967297,4294967298],"categories":["material","physics"]}}
```

| Call | Answer |
|---|---|
| `editor.copy_attributes { entity }` | `{ entity, categories: [{ category, components }] }`: what can be pasted |
| `editor.paste_attributes { entities, categories }` | `{ entities, categories, changed, undoable }`: `entities` counts the targets, `changed` the targets that differ now. When every value was equal already, `undoable` is false and the history has no new step |

| Category | Holds |
|---|---|
| `transform` | The local transform |
| `mesh` | The mesh, or the shape and size of a primitive |
| `material` | The material, or the color, roughness and metallic of a primitive |
| `lighting`, `rendering` | Lights and environment; visibility, layers and other draw settings |
| `physics` | Bodies, colliders and joints |
| `audio`, `animation`, `effects`, `ai` | Components of those systems |
| `gameplay` | Everything else, the game's own components included |

Names, ids, the hierarchy, and values the engine computes are never copied. A component that the
source lacks stays on the target. A material goes only to a target that has that kind of mesh,
unless `mesh` is pasted too. A reference to another entity is copied as it is.

In the window: Edit ▸ Copy attributes, then Edit ▸ Paste attributes, which asks for the categories.
`editor.menu_invoke` takes `Edit/Copy attributes` and `Edit/Paste attributes`.

## Errors

| `data.reason` | When |
|---|---|
| `command_panicked` | The method panicked; its edits were rolled back |
| `project_read_only` | Another editor holds the project; nothing ran |
| `nothing_to_copy` | The entity has no component that can be copied |
| `clipboard_empty` | `editor.paste_attributes` before `editor.copy_attributes` |
| `entities_empty`, `categories_empty` | An empty list |
| `unknown_category` | A name that is not in the table above |
| `not_found` | An entity does not exist; no target was changed |
| `feed_owned` | A target's component is driven by a live feed; no target was changed |
| `value_mismatch` | A value could not be stored in a target's component; no target was changed |
