# Editor command macros

A macro records a sequence of editor commands and replays them as **one** undo step. Record a
repeated edit once — spawn an entity, set a few properties, duplicate and reparent — and run it
again later with one call. If any step fails, the whole replay is rolled back and the scene is
left exactly as it was before the run.

Macros save as versioned `.macro.ron` project assets under the project's `macros/` folder, so
they follow the same frozen-format rules as every other editor file (a version bump needs a
migrator, and `cargo xtask check-formats` guards the shape).

| Method | What it does |
|---|---|
| `macro.record_start { name, record_deletes? }` | Begins recording under `name` (1..=64 path-safe characters). `record_deletes` sets the Delete option (below); left out, the option keeps its value. Returns `{ recording, steps, record_deletes }`. Until `macro.record_stop`, every mutating editor command run through the agent dispatcher is captured as a step: its command id and the typed arguments it was issued with. An entity id created by an earlier step in the same recording is stored as a bind; see below. |
| `macro.record_options { record_deletes? }` | Reads or sets the Delete option, also during a recording. Returns `{ recording, steps, record_deletes }`; `recording` is null when nothing records. |
| `macro.record_stop { name?, save?, parameters? }` | Ends the recording and saves the macro (unless `save: false`). `name` saves it under another name than the one it started with. A refusal (nothing captured, a bad parameter, a failed save) leaves the recording open. `parameters` is `[{ name, step, arg }]`, promoting the argument named `arg` of step `step` to an editable parameter `name` whose recorded value is its default. |
| `macro.run { name, dry_run?, parameters? }` | Replays the saved macro as one undo entry. `name` uses the same path-safe rule as `record_start`. `dry_run: true` returns the planned steps (`{ command, args }` each) without applying. `parameters` is `{ name: value }`, overriding promoted parameters. |
| `macro.list {}` | The names of the macros saved in the project, sorted. |

Record a spawn, promote its name to a parameter, and run it with another name:

```
macro.record_start {"name": "add_lamp"}
macro.record_options {"record_deletes": false}
editor.spawn {"name": "Lamp", "translation": [0, 1, 0]}
macro.record_stop {"parameters": [{"name": "label", "step": 0, "arg": "name"}]}
macro.list {}
macro.run {"name": "add_lamp", "parameters": {"label": "Porch lamp"}}
```

Each step records an `editor.*` command — `editor.spawn`, `editor.delete`, `editor.duplicate`,
`editor.reparent`, `editor.set_property`, `editor.add_component`, `editor.remove_component`,
`editor.command` and the other mutating editor methods. Undo/redo navigation and the macro
methods themselves are never recorded, so the recorded sequence is exactly the edit.

The command palette's **Record macro** command (`macro.toggle_record`) starts and stops recording
from the palette or a key binding. Run it once to record and again to stop. In the editor window
stopping opens a save dialog in the project's `macros/` folder, and the file name chosen becomes
the macro's name; the `.macro.ron` ending is optional. The recording stays open with every step
when the dialog is cancelled, when the name is not path-safe, and when the file is outside
`macros/`. **Discard macro recording** (`macro.discard_recording`) drops the steps. Without a
window, and when an agent runs `macro.toggle_record` through `editor.command`, no dialog opens and
the macro is saved as `Macro`.

## Delete commands

**Record Delete commands in macros** (`macro.toggle_record_deletes`, or `record_deletes` on the two
methods above) decides whether Delete commands become steps. It is on when the editor starts,
can change in the middle of a recording, and keeps its value for the next one. It is not saved
between sessions. With it off a Delete command still runs; only the step is left out.

A Delete command is a method whose action is `delete`, `delete_<what>` or `<what>_delete`,
`editor.command` running `outliner.delete`, and `editor.menu_invoke` with a path ending in
`/Delete`.

## Replay and rollback

`macro.run` wraps the steps in one undo transaction. Each step runs through the same dispatcher as
the original call. If a step errors, the transaction reverts the already-applied steps in reverse,
so the failed replay leaves the scene byte-identical; the error's `data.reason` is
`macro_step_failed` and `data.step` names the failing command. A successful run is one entry:
`editor.undo` once reverts the whole macro.

An entity id that an earlier step created is not stored as the bits from the recording session.
The argument (`entity`, `entities`, `parent`, `into`, `from` or `source`) becomes
`{"$bind": <step>, "$slot": <n>}`, where `n` is that entity's place among the user-visible
ids that step created (a name, a guid, or a transform), in ascending bit order. Editor
bookkeeping ids are not slots. Replay substitutes the id the same step creates this time, so
spawn-then-edit targets the new entity. An id that already existed in the scene stays a number.
Two replays from the same scene apply the same commands and the same property values. A spawn's
guid is chosen when that command runs, so the guid differs between runs. A bind that names a slot
the earlier step did not create fails with `data.reason` `macro_bind_missing` and rolls the replay
back. A command that is not recorded still runs. Recording notes the previous step's new entities
first, then closes the bind window, so a later step does not bind to an entity that the skipped
command created.

Promoted parameters let one recorded macro run with different values. The parameter is an editable
argument of one step; replay without an override uses the recorded value. An override replaces a
bind when the promoted argument is the bound entity id.

## Errors

| Code | When |
|---|---|
| `macro_step_failed` | A replayed step errored (`data.step` names it); the whole replay was rolled back. |
| `macro_bind_missing` | A step named an entity slot an earlier step did not create; the whole replay was rolled back. |
| `transaction_nested` / `transaction_missing` | The replay's undo transaction could not open or close (an agent already holds one). |

`macro.record_start` and `macro.run` refuse a name that is not path-safe (`invalid_params`):
1..=64 letters, digits, `-`, `_` or `.`, not starting or ending with `.`, and not containing `..`.
`macro.record_stop` refuses when no recording is in progress or nothing was captured, and when a
promoted parameter does not name a recorded argument; the recording stays open. `macro.run`
answers `not_found` for a name that is not saved, and `invalid_params` for an unknown parameter
override. Undo, redo, history navigation, transaction brackets, and commands that replace the
world (`editor.open_level`, a new level, and the same set the undo guard refuses during a
transaction) are not recorded. A `macro.run` while a recording is open is not expanded into that
recording.
