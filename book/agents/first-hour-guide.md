# Guided first-hour walk-through (agents)

The guided walk-through builds a small level step by step with the editor's ordinary tools: a new level, a floor, three
blocks, a moved block, a light, a player start, a save and a play session. Each step names the control or panel the
editor highlights while the step is current, and a check that reads the open level. When the current step's check
passes, the guide marks the step done and moves to the next one by itself, so the person (or an agent) only has to make
the edit the step asks for.

Progress is view state. Starting, moving between steps and skipping never push onto the undo stack; the level edits
are the undoable commands of the tools that made them.

## Steps

| # | Id | Highlight (`target`) | Done when |
|---|---|---|---|
| 0 | `new_level` | action `file.new_level` | the open level is a different level from the one open when the step started |
| 1 | `floor` | action `create.shape` | one more shape than when the step started |
| 2 | `blocks` | action `create.shape` | three more shapes than when the step started |
| 3 | `move` | panel `viewport` | a shape that existed when the step started has a different position |
| 4 | `light` | action `create.point_light` | one more light (directional, point, spot, rect or tube) |
| 5 | `player_start` | action `create.player_start` | one more player start |
| 6 | `save` | action `file.save_level` | the level has a file and no unsaved changes |
| 7 | `play` | action `play.play` | a play session is running |

An action target is a registered editor action id (the same ids as the command palette); a panel target is a dock
panel id. Content that was already in the level does not count: the counting checks compare against the counts taken
when the step became current, so going `back` to a step takes them again.

The editor re-runs the current step's check only when the open level, its saved path, the undo revision, the unsaved
flag, play mode or the number of entities changes, so an idle frame costs one comparison.

## `editor.first_hour { action, from? }`

```json
{"method": "editor.first_hour", "params": {"action": "steps"}}
{"method": "editor.first_hour", "params": {"action": "start", "from": "help_menu"}}
{"method": "editor.first_hour", "params": {"action": "status"}}
{"method": "editor.first_hour", "params": {"action": "next"}}
```

| Action | What it does |
|---|---|
| `steps` | Lists the steps: `{ steps: [{ index, id, title, body, target: { kind, id } }] }`. Changes nothing. |
| `status` | Re-runs the current step's check and reports progress. |
| `start` | Starts (or restarts) on the first step with every step pending. `from` is `help_menu`, `samples` or `agent` (the default) and comes back as `source`. |
| `next` | Moves to the next step. A step whose check has not passed is marked `skipped`. Past the last step the walk-through ends as `finished`. |
| `back` | Returns to the previous step (it becomes current with fresh counts) and the step left goes back to `pending`. |
| `skip` | Ends the walk-through; the current step is marked `skipped` and later steps stay `pending`. |

Every action except `steps` answers the status: `{ active, step, step_id, highlight: { kind, id } | null, source,
ended: finished|skipped|null, done, skipped, total, steps: [{ index, id, title, body, target, state }] }`, where
`state` is `pending`, `current`, `done` or `skipped`. `step` and `step_id` are `null` when no walk-through is running.
Titles and bodies are in the editor's language.

Error codes (lowercase `data.code`): `guide_not_running` (`next`, `back` or `skip` with no walk-through running),
`guide_at_first_step` (`back` on the first step). A missing or unknown `action`, a non-string parameter or an unknown
`from` is `F0002` (invalid params).

## Driving the walk-through as an agent

Start it, then make each step's edit with the method the highlighted control runs and read `status` to see the guide
move on:

| Step | Edit |
|---|---|
| `new_level` | `editor.new_level { template: "empty" }` |
| `floor`, `blocks` | `editor.create_entity { kind: "plane" }`, `editor.create_entity { kind: "cuboid" }` |
| `move` | `editor.set_transform { entity, translation }` |
| `light` | `editor.create_entity { kind: "point_light" }` |
| `player_start` | `editor.create_entity { kind: "player_start" }` |
| `save` | `editor.save_level { path }` |
| `play` | `editor.play`, then `editor.play_state` |

## Editor UI, highlight and keyboard

People start the walk-through from three places in the editor:

- **Help ▸ Guided walk-through…** (`help.first_hour`, `source: "help_menu"`), also in `editor.menu_list` and the command
  palette (`editor.command { run: "help.first_hour" }`).
- **Samples browser ▸ Start guided walk-through** (`samples.first_hour`, `source: "samples"`), which closes the Samples
  window and starts on step 0.
- `editor.first_hour { action: "start", from? }` from an agent.

While a run is active, a floating **Guided walk-through** step panel displays the step counter, a progress bar colored
from theme tokens (`accents.ok` done, `accents.log_info` current, `accents.unsaved` skipped, `well`/`line` pending),
the current step's localized title and instructions, a hint naming the highlighted control, and **Back**, **Next** and
**Skip** buttons (`first_hour.back`, `first_hour.next`, `first_hour.skip`). When the run finishes or is skipped, the
panel shows a short summary with a **Close** button (`first_hour.close`).

Each frame, the editor tracks only the active step's single `target` and strokes an outline around it in the active
theme's `accents.log_info` color (`HIGHLIGHT_STROKE_WIDTH` logical points, scaled with `appearance.ui_scale`):

- For a `panel` target (`viewport`), the outline frames the dock panel.
- For an `action` target (`file.new_level`, `create.shape`, `create.point_light`, `create.player_start`,
  `file.save_level`, `play.play`), the outline frames the toolbar button or open menu item when drawn; when the action
  lives inside a closed top-bar menu, the outline frames that menu's header until the menu is opened.

Keyboard and accessibility:

- Every control in the step panel, the Help menu and the Samples browser is reachable with Tab / Shift+Tab, activates
  with Enter or Space, and carries a localized AccessKit name.
- Outside text fields, drawers and active play sessions: `Alt+N` moves to the next step, `Alt+B` goes back one step,
  and `Escape` skips an active walk-through (or closes the finished/skipped banner). During Play, `Escape` continues to
  stop Play first rather than skipping the walk-through.
- See the [Guided first-hour walk-through](../user-guide/editor-guide/first-hour-guide.md) editor guide page for the
  end-user walk-through instructions.
