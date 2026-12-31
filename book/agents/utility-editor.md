# Utility AI editor

The editor's **Utility AI** tab edits both utility formats: the ECS reasoner's `.utility.ron`
([Utility AI](utility-ai.md), `docs/formats/utility-ron.md`) and the lockstep catalogue's `.detutility.ron`
([Deterministic AI core](det-ai-core.md#your-own-catalogue), `docs/formats/ai-det-utility.md`). It lists the options
(actions), each option's considerations with their input, curve kind and parameters, weight and multiplier flag, plots
every curve over 0..1, shows the runtime's validation error next to the option and consideration it names, scores
typed-in inputs (the preview), and, while the game plays, shows the watched reasoner's last decision. The
`editor.utility_*` methods drive the same document, undo stack and save path as the panel.

The editor does no scoring or validation of its own:

- validation is the runtime's: `regia_ai::Reasoner::new` for `.utility.ron` (codes are `UtilityAiError::reason`) and
  `regia_ai::det::UtilityCatalogue::from_file` for `.detutility.ron` (codes are `DetUtilityError::code`);
- a plot sample is `ResponseCurve::evaluate` of the document's crate at that x;
- the preview is `Reasoner::explain` over a blackboard of the typed values (`.utility.ron`), or `score_options_idx`
  and `ArgMaxIdx` over `UtilityCatalogue::explain` (`.detutility.ron`);
- the live view copies the running `UtilityReasoner`'s `last_report` and `explain`, the same reports
  `ai.utility_explain` answers.

## Rules

- An edit batch applies all or nothing. A batch that turns a valid document into an invalid one is refused with
  `invalid_asset`; `data.code` is the runtime's error code (`bad_range`, `bad_value`, `duplicate_name`, `empty`,
  `det_utility_unknown_input`, `det_utility_non_finite`, ...). Nothing changes and no undo step is added.
- A file that opens with an error (it parses, but the runtime would refuse it) takes any edit, so it can be repaired.
  `editor.utility_state` reports the error as `issue { code, message, option, consideration }`.
- `editor.utility_save` refuses an invalid document (`invalid_asset`): the runtime would not load the file. It writes
  the runtime's canonical text atomically.
- A document you did not change saves as the file's own bytes: an untouched Save writes nothing (`wrote: false`), and
  Save as copies the bytes, so comments, omitted defaults and the author's layout survive. Only an edit rewrites the
  file as canonical text.
- Save never silently replaces a file that changed on disk. If the file's bytes differ from what the editor read or
  last wrote, Save and Save all are refused with `disk_changed` and nothing is written. You choose: reload
  (`editor.utility_open` with the same path; your unsaved edits are dropped), keep yours (`editor.utility_save
  { overwrite: true }`), or save as another path. While the editor runs, the file watcher notices the change: a
  document with no unsaved edits reloads by itself; one with unsaved edits keeps them and shows the prompt
  (`disk_conflict: true` in `editor.utility_state`; `disk_changed` there reads the file each time). The panel's prompt
  has the same three choices: Reload from disk, Keep mine, or Save as.
- A `.utility.ron` field the format does not know (a typo such as `weigth`) would be dropped by a rewrite.
  `editor.utility_open` and `editor.utility_state` list such fields in `unknown_fields` (paths like
  `actions[0].weigth`). An untouched Save keeps them; saving an edit is refused with `unknown_field`, which names
  them, until you fix the file (it reloads) or pass `drop_unknown_fields: true`. `.detutility.ron` never has any: the
  catalogue parser refuses unknown fields at open (`det_utility_parse`).
- A save that writes is undoable. `editor.undo` right after saving an edit reverts the edit and the save together: the
  file gets its previous bytes back and, for a `.utility.ron`, the running agents get the restored definition.
  `editor.redo` writes the saved bytes again. Undo or redo refuses to write over a file that changed on disk since,
  says so and shows the prompt. Undo of the save that created a file leaves the file in place and marks the document
  unsaved. A save made after an undo ends the redo branch, like any new step.
- Saving a `.utility.ron` while the game plays hands the new definition to the play world's `UtilityDefs` for every
  reasoner whose `path` names that file. The reasoners rebind on their next step with their current action, cooldowns
  and generator kept (the hot-reload rule); `pushed` in `editor.utility_state` lists the paths.
- `.detutility.ron` has no live view in the editor: a catalogue runs inside the host's lockstep sim. Use the preview.

## Operations

`editor.utility_edit { ops }` takes these ops. Indices are positions as `editor.utility_state` lists them.

| `op` | Fields | Does |
|---|---|---|
| `add_option` | `name?`, `index?` | Adds an option with no considerations (default name `option_<n>`, default position the end). |
| `remove_option` | `option` | Removes an option. |
| `move_option` | `option`, `to` | Moves an option (the tie order of both formats). |
| `set_option` | `option`, `name?`, `weight?`, `cooldown?`, `momentum?`, `min_score?` | `weight`, `cooldown`, `momentum`: `.utility.ron`. `min_score`: `.detutility.ron`. |
| `add_consideration` | `option`, `input?`, `index?` | Adds a consideration on `input` (default `need` for `.utility.ron`, the first input for `.detutility.ron`) with a linear curve. |
| `remove_consideration` | `option`, `consideration` | Removes a consideration. |
| `move_consideration` | `option`, `consideration`, `to` | Moves a consideration within its option. |
| `set_consideration` | `option`, `consideration`, `input?`, `min?`, `max?`, `weight?`, `multiplier?` | `input` is the blackboard key or the catalogue input. `min`, `max`: `.utility.ron`. `weight`, `multiplier`: `.detutility.ron`. |
| `set_curve` | `option`, `consideration`, `kind?`, `slope?`, `exponent?`, `x_shift?`, `y_shift?`, `points?`, `m?`, `k?`, `b?`, `c?` | `kind` is a curve kind of the document's format (`curve_kinds` in the state). `slope`, `exponent`, `x_shift`, `y_shift`, `points` (`[[x, y], ...]`): `.utility.ron`. `m`, `k`, `b`, `c`: `.detutility.ron`. |
| `set_selection` | `mode`, `top_n?`, `margin?` | `.utility.ron`: `best`, or `weighted_random` (defaults `top_n` 3, `margin` 0.2). |
| `set_seed` | `seed` | `.utility.ron`: the weighted-random seed. |
| `set_description` | `text` | The `.utility.ron` description, the `.detutility.ron` name. |
| `add_input` | `name` | `.detutility.ron`: adds an input at the end. |
| `remove_input` | `name` | `.detutility.ron`: removes an input (a consideration still reading it makes the result invalid). |
| `rename_input` | `name`, `to` | `.detutility.ron`: renames an input and every consideration reading it. |

A field of the other format, an unknown op, a missing option or consideration, an unknown curve kind or selection
mode is `bad_op` (`data.reason`), with `op <i>:` in the message.

Curve kinds: `.utility.ron` `Linear`, `Quadratic`, `Logistic`, `Logit`, `Step`, `Piecewise`; `.detutility.ron`
`Linear`, `Quadratic`, `InverseQuadratic`, `Logistic`, `InverseLogistic`, `Plateau`, `Band`. The two sets are
different curves with different parameters (see [Choosing a navigation stack and a utility AI](../user-guide/choosing-navigation.md)).

## Methods

| Method | Class | Params | Result |
|---|---|---|---|
| `editor.utility_open` | edit_scene | `path?`, `create?`, `kind?` | `{ path, kind, options, valid, issue, revision, discarded_unsaved, unknown_fields }` |
| `editor.utility_state` | read | `samples?`, `preview?`, `ron?` | `{ path, kind, dirty, revision, valid, issue, selected, options, inputs?, selection?, seed?, description, curve_kinds, agents, live, catalogue_live, piecewise_controls, pushed, disk_changed, disk_conflict, unknown_fields, preview?, ron? }` |
| `editor.utility_edit` | edit_scene | `ops?`, `select?`, `label?` | `{ revision, valid, issue, selected }` |
| `editor.utility_save` | edit_scene | `path?`, `overwrite?`, `drop_unknown_fields?` | `{ path, kind, wrote }` |

Errors: `F0002` with `data.reason`: `not_open`, `bad_op`, `invalid_asset` (with `data.code`), `save_failed`,
`disk_changed` (the file changed on disk since it was opened or saved), `unknown_field` (an edit would drop fields the
`.utility.ron` format does not know), `bad_path`,
`missing_param`, `open_failed` (with `data.code`, the runtime's parse or version error), `path_outside_project`; a
missing file is `F0003`.

### `editor.utility_open`

Opens a `.utility.ron` or `.detutility.ron` (the kind comes from the suffix), or starts a new document with
`create: true`. A new document is the starter: one option `idle` with one linear consideration on `need`, valid in
both formats. `kind` (`utility` or `det_utility`) picks the format of a new document without a path; with a path the
suffix decides, and a `kind` that disagrees is `bad_path`. Without `create`, `path` is required (`missing_param`).
`discarded_unsaved` is true when the previous document had unsaved changes.

```json
editor.utility_open {"path": "assets/ai/guard.utility.ron"}
→ { "path": ".../assets/ai/guard.utility.ron", "kind": "utility", "options": 2, "valid": true, "issue": null,
    "revision": 1, "discarded_unsaved": false }
```

### `editor.utility_state`

The open document. Each option lists `index`, `name` and its fields (`.utility.ron`: `weight`, `cooldown`, `momentum`;
`.detutility.ron`: `min_score`) and `considerations`, each with `index`, `input` and its fields (`.utility.ron`: `min`,
`max`; `.detutility.ron`: `weight`, `multiplier`) and `curve` (kind and parameters). `samples` (2 to 1025) adds `plot`
to every consideration: `[[x, y], ...]` at evenly spaced x over 0..1, each y the runtime curve's value at that x (the
panel draws 65). `preview` is an object of input name to raw value; the answer's `preview` has the runtime's
`winner` and per option `score`, `eligible` and `considerations [{ input, raw, output }]`. `ron` adds the canonical
text (`null` while the document is invalid). `live` is `null` until the game plays; then it is `{ entity, path,
current_action, decisions, tick, now, matches_document, last_decision, explain }` where `last_decision` and `explain`
are `DecisionReport`s as `ai.utility_explain` answers them. `catalogue_live` is `null` for a `.utility.ron`.
For a `.detutility.ron` it is `{ winner, options: [{ name, score, considerations: [{ input, raw, output }] }] }`,
the catalogue explain of `preview` when that object was passed, otherwise of the panel's typed inputs (missing
names are 0). `piecewise_controls` is `[{ option, consideration, points }]` for every `Piecewise` curve, and
`[]` when the open file has none (including every `.detutility.ron`).

```json
editor.utility_state {"samples": 3, "preview": {"health": 20, "threat": 90}}
→ { "kind": "utility", "valid": true, "issue": null, "options": [ { "index": 0, "name": "attack", "weight": 1.0,
      "considerations": [ { "index": 0, "input": "health", "min": 0.0, "max": 100.0,
        "curve": { "kind": "Linear", "slope": 1.0, "exponent": 2.0, "x_shift": 0.0, "y_shift": 0.0, "points": [] },
        "plot": [[0.0, 0.0], [0.5, 0.5], [1.0, 1.0]] } ] } ],
    "preview": { "winner": "flee", "options": [ ... ] }, "live": null, "agents": [], ... }
```

### `editor.utility_edit`

One undoable edit: `ops` (at most 512) applied all or nothing, then `select` (an option index; `-1` clears it). `label`
names the undo entry. `editor.undo` reverts the whole batch.

```json
editor.utility_edit {"label": "tune", "ops": [
  {"op": "set_option", "option": 0, "weight": 0.75},
  {"op": "set_curve", "option": 1, "consideration": 0, "kind": "Quadratic", "exponent": 3.0}]}
→ { "revision": 2, "valid": true, "issue": null, "selected": 0 }

editor.utility_edit {"ops": [{"op": "set_consideration", "option": 0, "consideration": 0, "min": 100.0}]}
→ error F0002 { "reason": "invalid_asset", "code": "bad_range" }
```

### `editor.utility_save`

Saves to `path` (same kind) or to where the document was opened: an edited document as canonical text, an unchanged
one as the file's own bytes (`wrote: false` when the file already holds them). An untitled document needs a `path`
(`save_failed`); an invalid document is `invalid_asset`; a path of the other format is `save_failed`. A file that
changed on disk is `disk_changed` unless `overwrite: true`; an edit of a `.utility.ron` with `unknown_fields` is
`unknown_field` unless `drop_unknown_fields: true`. Save as another path never checks that path: you chose it.

```json
editor.utility_save {}
→ { "path": ".../assets/ai/guard.utility.ron", "kind": "utility", "wrote": true }

editor.utility_save {}
→ error F0002 { "reason": "disk_changed" }

editor.utility_save {"overwrite": true}
→ { "path": ".../assets/ai/guard.utility.ron", "kind": "utility", "wrote": true }
```

## Checking it

`cargo test -p regia_editor --lib utility_editor` runs the acceptance tests: `utility_editor_open_edit_save_round_trip`
(both formats: edit, save, reload equal, the runtime loads the file, undo restores), `invalid_edit_is_refused_with_invalid_asset`,
`curve_plot_samples_match_the_runtime_curve` (every kind of both formats, bit for bit),
`live_explain_shows_the_last_decision` (a seeded play world: the panel's decision is the reasoner's, and a save switches
the running agent), `preview_scores_typed_inputs_through_the_runtime` and
`the_panel_draws_headless_and_previews_once_per_frame`. The save rules (ADR-8691) are checked by
`review_untouched_save_keeps_the_file_bytes`, `review_utility_unknown_field_survives_an_untouched_save`,
`review_undo_after_save_restores_the_file_bytes`, `review_an_external_edit_is_not_overwritten_without_a_choice` and the
`fix_*` tests (unknown fields, Save as, the watcher's reload and prompt, Save all, undo and redo of a save with the
running agents, undo over a changed file).
