# Editor status bar, drawers and console line (agents)

ADR-7754. Code: `regia_editor::shell_status`, `regia_editor::drawers`, `regia_editor::console`.

## Status bar: `editor.status_bar`

The status bar's indicators are buttons (Tab reaches them, Enter or Space presses them):

| Indicator | Shows | Click |
|---|---|---|
| Content, Log | the drawer buttons (▾ while open) | toggle the content or log drawer (`view.content_drawer`, `view.log_drawer`) |
| Unsaved: N | documents with edits not on disk (hover lists them) | File ▸ Save all: opens the Save all dialog (every unsaved document in one list with checkboxes) |
| Jobs: N | running background jobs: the game build, package, cache clear, reflection capture bake, Import settings apply, navigation preview, the Content Browser import and the GI bake runner | a list with each job's progress and a Cancel that uses the job's own cancel path |
| Asset jobs: N (red with `· M failed`) | the Asset Jobs window's rows still to finish (imports, cooks, packages, Import settings applies and the thumbnail queue), and the failed ones; hidden when none are queued, running or failed (KI-ED-046) | opens the Asset Jobs window (`window.asset_jobs`) |
| Trace / ● Recording trace | whether the trace recorder writes | start or stop recording through `editor.trace_record` (the file opens in Diagnostics ▸ Timeline when it stops) |
| Problems: N | assets that failed or warned in the last validation run | open the Problems tab (`window.open_problems`) |
| revision slot | the branch and the changed-path count, from the revision-control status poll (`shell_status::RevisionSlot { label, tooltip }`, filled once per poll); the slot is drawn by the revision-control status bar button, not by the indicators | opens the Revision Control window |

`editor.status_bar {}` returns the same values (read only):

```json
{ "unsaved": { "count": 1, "documents": ["the level"] },
  "jobs": { "count": 2, "rows": [{ "id": "package", "label": "packaging linux", "progress": 0.25 },
                                 { "id": "capture_bake", "label": "baking reflection captures", "progress": null }] },
  "trace": { "recording": false },
  "problems": { "count": 3, "failed": 1, "warnings": 2 },
  "revision": null,
  "drawer": "log",
  "asset_jobs": { "count": 1, "queued": 0, "running": 1, "failed": 0 } }
```

`asset_jobs.count` is `queued + running` of the Asset Jobs window's rows; `jobs` above is the background tasks.

Cancel a job with `editor.cancel_task { id }` (the row's `id`); the GI bake runner's row `bake_gi` is
`editor.bake_gi_cancel`. `problems` is `null` before the first validation run.

## Drawers: `editor.drawer`

A drawer slides the Content Browser or the Output Log up from the bottom edge over the dock area (about
40 % of its height) without changing the dock layout. It closes on Esc, on its Close button, on a press
outside it (the status bar excepted) or when the keyboard focus moves to a widget outside it. While a
drawer is open, Esc only closes the drawer: it does not also stop play or ask to close the editor. Its Dock
button closes it and opens the panel as a normal tab. The content drawer is the Content Browser itself
(same folder and filters as its tab); while it is open, a docked Content tab shows a one-line note instead
of a second copy of the browser (ADR-8702). Ctrl+Shift+Space toggles the content drawer (not during play or
while a text field has the focus, like the palette's shortcuts); rebind
`view.content_drawer` in the command palette (F2) to move it. Opening the content drawer focuses its
Dock button; opening the log drawer focuses the console line. `view.dock_drawer` docks the open drawer
from the keyboard.

`editor.drawer { drawer, open?, dock? }`:

| Param | Type | Meaning |
|---|---|---|
| `drawer` | string | `content` or `log` (required) |
| `open` | boolean | open or close it (opening one closes the other) |
| `dock` | boolean | `true` closes it and opens its panel as a tab (next frame) |

Result: `{ drawer, open, docked, open_drawer: "content" | "log" | null }`. Without `open` or `dock` it
only reports.

## Console line: `editor.console_run`, `editor.console_complete`

The log drawer and the Output Log tab end with a console line. It runs:

- an editor command id: `edit.undo` (runs `editor.command { run: "edit.undo" }`; the log prints the
  palette's status line);
- an agent method with JSON parameters: `editor.focus {"entities": [12]}` (no parameters: `{}`);
- a project console variable, when the project registers any (`console::ConsoleVars::register`):
  `name` prints it, `name value` sets it.

Commands and methods go through the same dispatcher as an agent call (`regia_agent::call_local`): the
permission profile of `.regia/agent.toml`, the parameter checks, the rate limits and the audit log apply,
so a line answers exactly what the agent call answers. A line the person types is audited and stamped in
`agent.changes` as client `editor:console` (not as the connected agent). A line an agent sends through
`editor.console_run` stays that agent's: a scoped tool token (`tools.*` launches) keeps its scope, so the
inner command or method is refused with `tool_scope_denied` when the scope does not list it, exactly as a
direct call would be. The line and its result are printed to the Output Log (target
`regia_editor::console`).

Keys: Enter runs, Tab completes (a single match completes and adds a space; several extend to their
common prefix and are listed under the line with their parameters from the schema), Up and Down walk the
history, Shift+Tab moves the focus back out of the line. The history is kept per project in `.regia/console_history.txt` (one line per entry, newest
last, 200 lines) and survives a restart.

`editor.console_run { line }` runs a line as typed there (it joins the history). Result:
`{ line, reply, printed, pending }`: `reply` is the called method's own reply for a method; for a
variable, a read is `{ var, value, source, parked }` (where the value came from and whether it is parked,
see the Console Variables panel section below) and a set
is `{ var, value, previous }`, `printed` the log line; `pending: true` when the method answers in a later frame (the
log prints it then). An error of the called method is returned as that error.

`editor.console_complete { prefix }` is Tab: `{ prefix, line, count, completions: [{ text, kind, hint }] }`
with `kind` `command`, `method` or `var` and `hint` the title, the parameters (`entity: integer,
frame?: boolean`, `?` = optional) or the value.

## Errors

| Code | When |
|---|---|
| `console_empty_line` | `line` is missing or empty |
| `console_unknown_name` | the first word is not a command id, a method or a variable (the hint names close ones) |
| `console_bad_params` | the text after a method is not a JSON object; `prefix` is not a string |
| `console_command_args` | a command id was given arguments |
| `console_nested` | the line calls `editor.console_run` or `editor.console_complete` |
| `console_no_reply` | a deferred method ended without answering |
| `bad_drawer` | `drawer` is not `content` or `log` |
| `bad_param` | `open` or `dock` is not a boolean |

## Quick settings

The main toolbar's Quick settings menu gathers: Snap and its move, rotate and scale steps (the viewport
toolbar's Snap, `editor.set_snap`), Realtime viewport (`view.toggle_realtime`), the main viewport's Grid,
Icons, Bounds, Colliders and Stats flags and Preview sun and sky (its Show menu, `editor.set_viewport`),
Autosave on or off (Preferences ▸ Autosave interval: off writes 0, on restores the default;
`editor.prefs_set`) and the Play button default (`play.default_mode`, `editor.play_mode`, see
[Play button mode](pie-modes.md)). Each entry changes the same state as its home control.

## Console Variables panel: `editor.console_vars`, `editor.console_var_edit`

The **Console Variables** tab (panel id `console_vars`; View ▸ Panels ▸ Console Variables, or the palette's
`window.open_console_vars`) lists the project's console variables, the same registry the console line
reads and sets, as an ordered list. Each row has its list position, up and down buttons that move it, the
name (hover shows the help text), the value field, a **Park** checkbox and the source of the current value:

| Source | The current value came from |
|---|---|
| `registered` | the value the variable was registered with (its default); a parked variable shows this |
| `console` | a `name value` console line (typed, or sent with `editor.console_run`) |
| `panel` | the panel's value field |
| `agent` | `editor.console_var_edit` |

Type a value and press Enter or Tab to set it (Escape drops the typed text). **Park** sets the current
value aside and puts the registered default in force without removing the variable; clearing it puts the
set-aside value and its source back. Setting a value of a parked variable (on the console line or by an
agent) unparks it. The list starts in registration order; registering a name again keeps its place and
resets it to its new default.

Console variables are session state, not a document: edits here, like `name value` on the console line,
are not on the undo stack and are not saved.

`editor.console_vars {}` lists the registry in list order: `{ count, vars: [{ index, name, value, default,
source, parked, parked_value, help }] }` (`parked_value` is the set-aside value, or `null`).

`editor.console_var_edit { name, value?, park?, index? }` does what the panel does, with source `agent`:
`value` sets the value (unparks), then `park` parks (`true`) or unparks (`false`), then `index` moves the
variable to that list position (0 = first). At least one of the three is required. The reply is the
variable's row as `editor.console_vars` lists it, plus `previous` (the value before) when `value` was given.

```json
{"method": "editor.console_var_edit", "params": {"name": "game.speed", "value": "2.5"}}
{"index": 0, "name": "game.speed", "value": "2.5", "default": "1.0", "source": "agent", "parked": false, "parked_value": null, "help": "time scale", "previous": "1.0"}
```

| Code | When |
|---|---|
| `console_var_bad_params` | `name` is missing, `value` is not a string, `park` is not a boolean, `index` is not a whole number from 0, or none of `value`, `park`, `index` was given |
| `console_var_unknown` | no console variable has that name (nothing changes) |
| `console_var_index_out_of_range` | `index` is not below the number of variables (nothing changes, not even `value`) |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.console_complete
editor.console_run {"line": "<line>"}
editor.drawer {"drawer": "content"}
editor.status_bar
editor.console_vars
```
