# Live tuning

Panel id: `live_tuning`.

The **Live Tuning** tab changes the numbers behind a game's feel while the game runs: walk speed, jump
height, camera distance, a vehicle's grip, a weapon's recoil. Each number is a **dial**. You move it, the
game uses the new value on its next tick, and you keep playing. When the feel is right you save the
values to a file or export them as a patch. Depth for agents and for game code:
[Live tuning (agents)](../../agents/live-tuning.md).

The tab talks to a game that runs as **its own process**: one you launched from the editor, one on a
device, or one you started yourself. The toolbar's ordinary **▶ Play** runs inside the editor and is not
listed here. To tune a vehicle file in ordinary Play, use [Vehicle tuning](vehicle-tuning.md).

## Before you start

- The game needs dials. The third-person and top-down templates come with character and camera dials
  (tabs **CTRL** and **CAM**), and the first-person template comes with camera dials. To add your own, see
  [Live tuning (agents)](../../agents/live-tuning.md).
- The game must be a development build with the agent feature, which is what the editor launches and
  what `cargo run` builds in a new project. A release build locks its dials. To let testers tune one, see
  [Tune a release build](#tune-a-release-build).
- In a networked game only the host, or a single-player session, can change dials.

## Tune a running game

1. Open your project and a level in the editor.
2. In the launch bar at the top of the **Output Log**, set **Launch:** to **Standalone** and select
   **Launch standalone**. The first launch compiles the game and takes much longer than later ones.
   [Launch the game from the editor](launch.md) covers the other targets.
3. Open **Window ▸ Live Tuning**. With one game running the tab finds it by itself. While the game is
   still starting, the tab shows "No running game is attached."
4. Pick a tab. **All** lists every dial; the other tabs hold one group each, with the number of
   changed dials in parentheses.
5. Move a slider, tick a checkbox or pick from a drop-down. The gold tick on a slider marks the shipped
   value. A changed dial shows its difference, and the header shows **TUNED**.
6. Switch to the game window and feel the change. Go back and forth as often as you like.
7. Keep the result with one of the buttons in the next section.

**Search** matches a dial's name, label and group. **Changed** hides every dial that is still at its
shipped value.

## Keep, compare or undo your changes

| Action | Control | Agent method |
|---|---|---|
| Read the dials again | **Refresh** (the list also refreshes by itself) | `editor.tune_list` |
| Change a dial | its slider, checkbox or drop-down | `editor.tune_set { id, value }` |
| See how many dials differ from shipped | **Diff** | `editor.tune_diff` |
| Write the values as the new shipped baseline | **Save to data** | `editor.tune_save { path }` |
| Write only the changed dials, to share or review | **Export patch** | `editor.tune_export { path }` |
| Set every dial back to its shipped value | **Revert to shipped** | `editor.tune_reset` |
| Store the current values under a name | the name field, **Save as preset** | `editor.tune_preset_save { name }` |
| See who changed what, and when | **Journal** | `editor.tune_journal` |

- **Save to data** writes `saved.tune.ron` in the project folder. Edit ▸ Undo restores the previous
  file. The button is hidden, and the tab says "Shipped values live in code.", when the game keeps its
  shipped values in its source. Use **Export patch** there and copy the numbers into the code.
- **Export patch** writes `patch.tune.ron` in the project folder. This is the file to send to someone
  else on the team.
- Both buttons replace the file from last time. Rename a file you want to keep.
- Both need an open project; without one the tab says "Open a project before saving."

## Choose which game to tune

The drop-down at the top reads **Automatic** and uses the only running game. With several running, the
tab says "More than one game is running."; pick one from the list. It holds launched games, separate
play processes and games on a device.

To tune a game the editor did not start, run the game with the environment variable `REGIA_AGENT_DIR` set
to an empty folder of your choice, type that folder into the field beside the drop-down, and select
**Attach** (`editor.tune_attach { dir }`). A saved launch profile with the **External program** target sets
the variable for you: see [Launch the game from the editor](launch.md#start-a-program-you-already-built).

## Pin any field

A field that has no dial can still get one. Right-click the field in the
[Inspector](inspector.md) and choose **Pin to Live Tuning** (`editor.tune_pin`). Pins are stored in
`config/live_pins.tune.ron`. Unlike the game's dials, pins also work in ordinary Play:

- While you edit, moving a pin changes the level, and Undo reverts it.
- While you play, moving a pin changes only the running session. The first **Stop** then leaves play
  running and opens this tab. **Keep** copies the changed values to the level as one undo step; **Discard**,
  or a second **Stop**, drops them.

## Keyboard

The tab has no shortcuts of its own. Every control takes focus with Tab.

## Tune a release build

A game built with `--release` still lists its dials, but a change is refused with "live editing is off in
this build". That keeps players from editing a shipped game. To hand testers a fast build they can tune:

1. Open `game/Cargo.toml` in your project and add a `regia_tune` line under `[dependencies]`. Copy the
   `regia_scene` line, change the name to `regia_tune` (also at the end of a `path`), and add
   `features = ["dev"]`:

   ```toml
   regia_tune = { path = "/path/to/regia/crates/regia_tune", features = ["dev"] }
   ```

2. Run `regia run --release` in the project folder. The game starts with its agent endpoint on, and
   [the tab can attach to it](#choose-which-game-to-tune).

Take the line out again before you build the version you ship. A game that makes its own dial set in code
can use `TuneSet::with_live_edit(true)` instead.

## Known limits

- One dial controls every object with that component. The first change writes the dials' current values to
  all of them, so a character that had its own walk speed in the level takes the dial's speed until the
  game restarts.
- There is no button that resets a single dial. Move the slider to the gold tick, or have an agent call
  `editor.tune_reset { id }`.
- Presets are saved here but not applied here. An agent applies one with `tune.preset_apply` on the game.
- The changes live in the running game. Close it without saving or exporting and they are gone.

See also: [Launch the game from the editor](launch.md), [Vehicle tuning](vehicle-tuning.md),
[Play-in-editor](play-in-editor.md), [Check that a vehicle still feels right](../../how-to/play/check-vehicle-feel.md).
