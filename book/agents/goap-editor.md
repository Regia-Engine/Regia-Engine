# GOAP editor

The editor's **GOAP** tab edits a `.goap.ron` (format `ai-goap` v1, `docs/formats/ai-goap.md`): the fact table, the
actions with their preconditions and effects (shown as chips) and leaves, the goals with their priorities, conditions
and weights, the runtime's validation error next to the row it names, and a "plan from state" preview. The
`editor.goap_*` methods drive the same document, undo stack and save path as the panel. `ai.goap_validate` checks a
file without the editor, in any app. The user guide section is
[Authoring GOAP in RON and the editor](../user-guide/goap.md#authoring-goap-in-ron-and-the-editor).

The editor does no planning or validation of its own:

- validation is `regia_ai::goap_asset::GoapDef::validate` (codes are `GoapDefError::code`);
- the preview is `GoapDef::compile_asset` and the runtime `Planner::plan` with the cache off; with no goal named it
  plans for the goal `GoapAsset::pick_goal` picks, as a running `GoapAgent` without a goal name does;
- saving writes `GoapDef::to_ron`, the canonical text the cook also writes.

## Rules

- An edit batch applies all or nothing. A batch that turns a valid document into an invalid one is refused with
  `invalid_asset`; `data.code` is the runtime's code (`bad_cost`, `duplicate_name`, `unknown_fact`,
  `fact_kind_mismatch`, `conflicting_condition`, `too_many`, `bad_priority`, `bad_weight`, `empty_name`). Nothing
  changes and no undo step is added.
- An op that names a fact the table does not declare is `unknown_fact` (before anything else is checked).
- A file that opens with an error (it parses, but the runtime would refuse it) takes any edit, so it can be repaired.
  `editor.goap_state` reports it as `issue { code, message, section, index }` (`section` is `fact`, `action` or `goal`).
- `editor.goap_save` refuses an invalid document (`invalid_asset`). It writes the canonical text atomically. Agents
  running the file pick it up through the asset hot reload: they rebind on the next frame and replan on the next fixed
  step. While the game plays in the editor, the save also hands the definition straight to the play world's
  `GoapDefs` for every `GoapAgent` whose `path` names the file; `pushed` in `editor.goap_state` lists those paths.

## Operations

`editor.goap_edit { ops }` takes these ops. Actions and goals are positions as `editor.goap_state` lists them; facts
are names. A value is `true`/`false` for a `bool` fact and a whole number for an `int` fact.

| `op` | Fields | Does |
|---|---|---|
| `set_name` | `text` | Sets the file's name. |
| `add_fact` | `name`, `kind` | Declares a fact (`bool` or `int`) at the end of the table. |
| `remove_fact` | `name` | Removes a fact (a condition or effect still using it makes the result invalid). |
| `rename_fact` | `name`, `to` | Renames a fact and every condition, effect and weight using it. |
| `set_fact_kind` | `name`, `kind` | Changes a fact's kind. |
| `add_action` | `name?`, `cost?`, `index?` | Adds an action with no conditions or effects (default name `action_<n>`, cost 1, at the end). |
| `remove_action` | `action` | Removes an action. |
| `move_action` | `action`, `to` | Moves an action (the planner's tie-break order). |
| `set_action` | `action`, `name?`, `cost?`, `leaf?` | Sets fields; `leaf: ""` clears the leaf. |
| `add_precondition` | `action`, `fact`, `cmp?`, `value` | `cmp` (`eq`, `ne`, `lt`, `le`, `gt`, `ge`; default `eq`) is for `int` facts only. |
| `remove_precondition` | `action`, `index` | Removes a precondition. |
| `add_effect` | `action`, `fact`, `value`, `add?` | `bool` fact: assigns. `int` fact: assigns, or adds with `add: true`. |
| `remove_effect` | `action`, `index` | Removes an effect. |
| `add_goal` | `name?`, `priority?` | Adds a goal with no conditions (default name `goal_<n>`, priority 0). |
| `remove_goal` | `goal` | Removes a goal. |
| `set_goal` | `goal`, `name?`, `priority?` | Sets fields. |
| `add_condition` | `goal`, `fact`, `cmp?`, `value` | As `add_precondition`, on a goal. |
| `remove_condition` | `goal`, `index` | Removes a condition (and its weight when no other condition uses the fact). |
| `set_weight` | `goal`, `fact`, `weight?` | Sets a heuristic weight; without `weight` clears it. |

An unknown op, a missing action, goal or row, a value of the wrong kind, `cmp` on a `bool` fact, `add` on a `bool`
fact or an unknown kind is `bad_op` (`data.reason`), with `op <i>:` in the message.

## Methods

| Method | Class | Params | Result |
|---|---|---|---|
| `editor.goap_open` | edit_scene | `path?`, `create?` | `{ path, facts, actions, goals, valid, issue, revision, discarded_unsaved }` |
| `editor.goap_state` | read | `ron?` | `{ path, name, dirty, revision, valid, issue, selected_action, selected_goal, pushed, live, facts, actions, goals, ron? }` |
| `editor.goap_edit` | edit_scene | `ops?`, `select_action?`, `select_goal?`, `label?` | `{ revision, valid, issue, selected_action, selected_goal }` |
| `editor.goap_preview` | read | `start?`, `goal?`, `max_nodes?` | `{ goal, satisfied, steps: [{ name, cost, leaf }], total_cost, nodes_expanded, error }` |
| `editor.goap_save` | edit_scene | `path?` | `{ path }` |
| `ai.goap_validate` | read | `path?`, `text?` | `{ path, ok, code, message, name?, bool_facts?, int_facts?, actions?, goals? }` |

Errors of the `editor.goap_*` methods: `F0002` with `data.reason`: `not_open`, `bad_op`, `invalid_asset` (with
`data.code`), `unknown_fact`, `save_failed`, `bad_path`, `missing_param`, `open_failed` (with `data.code`, the
runtime's parse or version error), `path_outside_project`; a missing file is `F0003`.

### `editor.goap_open`

Opens a `.goap.ron`, or starts a new document with `create: true` (the starter: facts `has_tool` and `done`, an action
`work`, a goal `finish`; valid). Without `create`, `path` is required (`missing_param`); a path that is not a
`.goap.ron` is `bad_path`. `discarded_unsaved` is true when the previous document had unsaved changes.

```json
editor.goap_open {"path": "assets/ai/woodcutter.goap.ron"}
→ { "path": ".../assets/ai/woodcutter.goap.ron", "facts": 4, "actions": 4, "goals": 1, "valid": true,
    "issue": null, "revision": 1, "discarded_unsaved": false }
```

### `editor.goap_state`

The open document. `facts` is `[{ name, kind }]`. Each action lists `index`, `name`, `cost`, `leaf`, `requires` and
`effects`; each goal `index`, `name`, `priority`, `conditions` and `weights`. A condition is `{ fact, value, label }`
for a `bool` fact and `{ fact, cmp, value, label }` for an `int` fact; an effect is `{ fact, value, label }` or, for an
`int` fact, `{ fact, value, add, label }`. `label` is the chip text (`has_axe`, `!has_axe`, `wood >= 2`, `wood += 1`,
`wood = 3`). `live` is the running agents while the game plays, `[{ entity, path, action, steps, planning }]`,
and `[]` when it is not. A pump updates `live` even when nothing was just saved; `pushed` still lists only the
paths a save handed to the play world. `ron: true` adds the canonical text (`null` while the document is invalid).

```json
editor.goap_state {}
→ { "valid": true, "issue": null, "facts": [ { "name": "has_axe", "kind": "bool" }, ... ],
    "actions": [ { "index": 3, "name": "craft_table", "cost": 1.0, "leaf": null,
      "requires": [ { "fact": "wood", "cmp": "ge", "value": 2, "label": "wood >= 2" } ],
      "effects": [ { "fact": "has_table", "value": true, "label": "has_table" },
                   { "fact": "wood", "value": -2, "add": true, "label": "wood -= 2" } ] } ], ... }
```

### `editor.goap_edit`

One undoable edit: `ops` (at most 512) applied all or nothing, then `select_action` and `select_goal` (row indices;
`-1` clears). `label` names the undo entry. `editor.undo` reverts the whole batch.

```json
editor.goap_edit {"label": "sawmill", "ops": [
  {"op": "add_fact", "name": "has_saw", "kind": "bool"},
  {"op": "add_action", "name": "saw_planks", "cost": 0.5},
  {"op": "add_precondition", "action": 4, "fact": "has_saw", "value": true},
  {"op": "add_effect", "action": 4, "fact": "wood", "value": 3, "add": true}], "select_action": 4}
→ { "revision": 2, "valid": true, "issue": null, "selected_action": 4, "selected_goal": 0 }

editor.goap_edit {"ops": [{"op": "set_action", "action": 0, "cost": -1.0}]}
→ error F0002 { "reason": "invalid_asset", "code": "bad_cost" }

editor.goap_edit {"ops": [{"op": "add_precondition", "action": 0, "fact": "ghost", "value": true}]}
→ error F0002 { "reason": "unknown_fact" }
```

### `editor.goap_preview`

Plans from `start` (fact name to value; `true`/`false` or a number for a `bool` fact, non-zero is true; facts left
out are false / 0) toward `goal`, or toward the goal the runtime picks by priority. `max_nodes` (1 to 200000, default
10000) is the expansion budget. `error` is `no_plan`, `limit_reached` or `invalid_action` when the search fails;
`satisfied` is true (and `steps` empty) when the start already satisfies the goal; `goal` is `null` when every goal
holds. Refusals: `invalid_asset` (with `data.code`) for a document that does not compile, `unknown_fact` for a start
fact the table does not declare, `bad_op` for an unknown goal or a bad `max_nodes`.

```json
editor.goap_preview {"start": {"axe_available": true}}
→ { "goal": "table", "satisfied": false, "total_cost": 4.0, "nodes_expanded": 4, "error": null,
    "steps": [ { "name": "pick_up_axe", "cost": 1.0, "leaf": "game::PickUpAxe" },
               { "name": "chop", "cost": 2.0, "leaf": "game::Chop" },
               { "name": "craft_table", "cost": 1.0, "leaf": null } ] }
```

### `editor.goap_save`

Saves the canonical text to `path` or to where the document was opened. An untitled document needs a `path`
(`save_failed`); a path that is not a `.goap.ron` is `bad_path` (from an agent) or `save_failed`; an invalid document is
`invalid_asset` (with `data.code`).

```json
editor.goap_save {}
→ { "path": ".../assets/ai/woodcutter.goap.ron" }
```

### `ai.goap_validate`

The runtime's verdict on a project `.goap.ron` (`path`, project-relative) or on RON `text`, in any app (no plugin
needed). A file that is read but refused is an answer, not an error: `ok: false` with `code` (a `GoapDefError::code`:
`parse`, `newer_version`, `unsupported_version`, `text_too_large`, `unknown_fact`, `fact_kind_mismatch`,
`duplicate_name`, `empty_name`, `too_many`, `conflicting_condition`, `bad_cost`, `bad_priority`, `bad_weight`) and
`message`. A valid file answers `ok: true` with `bool_facts` and `int_facts` (in fact-index order), `actions`
(`name`, `cost`, `leaf`) and `goals` (`name`, `priority`). Errors: `F0002` with `data.reason` `missing_param` (neither
`path` nor `text`) or `bad_path` (absolute, `..`, or not a `.goap.ron`); `F0003` with `data.reason` `not_found` for a
file that cannot be read, a pipe or a device included.

```json
ai.goap_validate {"path": "assets/ai/woodcutter.goap.ron"}
→ { "path": "assets/ai/woodcutter.goap.ron", "ok": true, "code": null, "message": null, "name": "woodcutter",
    "bool_facts": ["has_axe", "axe_available", "has_table"], "int_facts": ["wood"], "actions": [ ... ], "goals": [ ... ] }

ai.goap_validate {"text": "(format_version: 1, actions: [(name: \"x\", cost: -1.0)])"}
→ { "path": null, "ok": false, "code": "bad_cost", "message": "bad_cost: action `x` has cost -1 (finite and at least 0)" }
```

## Checking it

`cargo test -p regia_editor --lib goap_editor` runs `goap_editor_open_edit_preview_save_round_trip` (open, edit with
chips, preview equals the runtime planner, save, reload equal, the runtime loads the file, undo and redo),
`invalid_goap_edits_are_refused_with_named_reasons`, `a_save_while_playing_replans_the_running_agents` (a play
world's agent switches plans after a save) and `the_panel_draws_headless_and_previews_once_per_frame`.
`cargo test -p regia_ai --test goap_asset` runs the runtime side: `goap_ron_compiles_to_the_same_plans_as_code` (50
seeded start states each against two code-built planners), `bad_goap_assets_are_refused_with_named_errors`,
`newer_version_is_refused` and `hot_reload_replans_on_the_next_tick` (fixed steps).
