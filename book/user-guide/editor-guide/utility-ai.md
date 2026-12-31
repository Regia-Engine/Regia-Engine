# Utility AI

The **Utility AI** tab edits a utility AI file: a `.utility.ron` for the ECS utility reasoner, or a `.detutility.ron`
catalogue for a lockstep simulation. It lists the options, shows each option's considerations with a plot of every
response curve, says in red when the game would refuse the file, scores input values you type in, and, while the game
plays, shows what a running agent decided. Depth: [Utility AI editor (agents)](../../agents/utility-editor.md),
[Utility AI (agents)](../../agents/utility-ai.md), [Navigation and AI](../navigation-ai.md#tuning-utility-curves).

## Opening it

**View ▸ Panels ▸ Utility AI**, or the palette command `window.open_utility_ai`. An agent brings it forward with
`editor.layout_apply {"open": "utility_ai"}` and opens a file with `editor.utility_open`. It has no key.

## Walk-through: tune a guard

1. Type `assets/ai/guard.utility.ron` in the path box and click **Open**, or click **New .utility.ron** for a starter
   file with one option (**New .detutility.ron** starts a lockstep catalogue).
2. Click an option in the **Options** list. On the right: its **Name** (press Enter or click away to rename), its
   numbers (**weight**, **cooldown**, **momentum** for a `.utility.ron`; **min_score** for a `.detutility.ron`) and its
   **Considerations**.
3. Each consideration shows its input (a blackboard **key** with **min** and **max** for a `.utility.ron`; an
   **input** from the catalogue with **weight** and **multiplier** for a `.detutility.ron`), the **curve** kind and the
   kind's numbers, and a plot of the curve from 0 to 1. Hover the plot to read the value at a point.
4. Drag a number. The plot follows, and each drag is one undo step. If the game would refuse the result (for example
   **min** dragged up to **max**), the change does not happen and a red line says why.
5. Open **Preview**, type a value for each input and read the winner, each option's score and each consideration's
   input and output.
6. Press Play. **Live decision** lists the agents that run a utility reasoner: pick one to see its last decision. A
   dot on each plot marks the input that agent saw.
7. Click **Save** (or **Save as** with a path in the box). While the game plays, agents running this file use the new
   numbers from their next step and keep their current action.

**New** and **Open** warn once when the open file has unsaved changes; press again to discard them.

## Actions

| Action | Control / key | Agent method |
|---|---|---|
| Open a file, start a new one | Path box and **Open**, **New .utility.ron**, **New .detutility.ron** | `editor.utility_open` |
| Add, move, rename or remove options and considerations, change curves and numbers, edit piecewise points | **Add option**, **Move up**, **Move down**, **Remove option**, **Add consideration**, **Up**, **Down**, **Remove**, **Add point**, **Delete**, the number fields, the curve box | `editor.utility_edit` |
| Read the file, its plots and its error | The option list, the plots, the red line | `editor.utility_state` (`samples`) |
| Score typed-in inputs | **Preview** | `editor.utility_state` (`preview`) |
| Watch a running agent | **Live decision** (a `.utility.ron` reasoner while playing, or a `.detutility.ron` catalogue explain of the typed inputs) | `editor.utility_state` (`live`, `catalogue_live`) |
| Save | **Save**, **Save as** | `editor.utility_save` |
| Undo, redo | **Undo**, **Redo**, Ctrl+Z, Ctrl+Y | `editor.undo`, `editor.redo` |

## Keyboard

The panel handles no keys of its own. Tab and Shift+Tab move between controls; Space or Enter presses the focused
button ([Editor guide](index.md)).

## Known limits

- The points of a `Piecewise` curve are **x** and **y** fields with **Add point**, **Up**, **Down** and **Delete**.
  Fewer than two points, a non-finite coordinate, or an x order that is not strictly increasing is refused and the
  file stays as it was. `editor.utility_edit` `set_curve` `points` is the same edit.
- A `.detutility.ron` **Live decision** section shows the catalogue explain of the typed inputs (each consideration's
  input, raw value and curve output). That is the editor's score of those numbers. The lockstep sim's explain call is
  separate and is not wired here.
- The game reports one error at a time, so the panel shows the first one; fix it and the next one shows.
