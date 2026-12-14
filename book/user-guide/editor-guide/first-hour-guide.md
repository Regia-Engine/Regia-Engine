# Guided first-hour walk-through

The **Guided walk-through** builds a small playable level inside the editor step by step. It highlights
the menu, button or panel needed for each step and moves forward on its own as soon as you make each
edit with the editor's ordinary tools. Depth:
[Guided first-hour walk-through (agents)](../../agents/first-hour-guide.md).

## Start it

You can start (or restart) the walk-through from three places:

- **Help ▸ Guided walk-through…** in the top menu bar.
- **Start guided walk-through** at the bottom of **Help ▸ Samples…** (the Samples window closes and
  the walk-through opens).
- The command palette (`Ctrl+P` / `Ctrl+Shift+P`): pick **Guided walk-through…** (`help.first_hour`).

## What the steps build

| Step | What you do | What the editor highlights |
|---|---|---|
| 1. Start a new level | Choose **File ▸ New level…** and pick the empty template. | **File** header, then **New level…** when opened |
| 2. Add a floor | Open **Create ▸ Shape** and add a shape; scale it wide and flat in the Inspector. | **Create** header, then **Shape** when opened |
| 3. Add three blocks | Add three more shapes as walls or steps. | **Create** header, then **Shape** when opened |
| 4. Move a block | Select a shape in the **Viewport** and drag the move gizmo, or edit its position in the Inspector. | **Viewport** panel |
| 5. Light the level | Open **Create** and add a **Point light**. | **Create** header, then **Point light** when opened |
| 6. Place a player start | Open **Create** and add a **Player start** on the floor. | **Create** header, then **Player start** when opened |
| 7. Save the level | Choose **File ▸ Save level** and name the level file. | **File** header, then **Save level** when opened |
| 8. Play it | Press **▶ Play** on the play toolbar. Press **Escape** or **Stop** to return to editing. | **▶ Play** button on the play toolbar |

Each step measures changes made after that step began, so entities that were already in an open level
do not complete later steps by accident.

## Step panel and controls

While the walk-through runs, the floating **Guided walk-through** window shows:

- a segmented progress strip across all eight steps (completed, current, skipped and remaining);
- the current step's title, instructions and the control being highlighted;
- **Back** (returns to the previous step), **Next** (advances to the next step; an incomplete step is
  marked skipped) and **Skip** (ends the walk-through early).

When the walk-through finishes or is skipped, the window shows a short completion summary with a
**Close** button.

## Keyboard and accessibility

- **Tab** / **Shift+Tab** moves focus across **Back**, **Next**, **Skip** and **Close**; **Enter** or
  **Space** activates the focused button.
- **Alt+N** advances to the next step; **Alt+B** returns to the previous step (ignored while typing in
  a text field, while a drawer is open, or during Play).
- **Escape** skips an active walk-through or closes the summary banner when no play session, text field
  or drawer owns it. During Play, **Escape** stops Play first and does not skip the walk-through.
- All colors come from the active editor theme and scale with **UI scale** (`appearance.ui_scale`).

Walk-through progress is session view state: starting, stepping, skipping and closing never push onto
the undo stack, while every level edit you make uses the normal global undo history.
