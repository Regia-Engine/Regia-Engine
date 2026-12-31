# Launch the game from the editor

The toolbar's **▶ Play** runs your level inside the editor. The **launch bar** runs the real game instead:
its own program, in its own window, on this computer or on a device. It is not a dock tab. It sits at the
top of the [Output Log](output-log.md), and saved setups live in **Window ▸ Launch Profiles**. Depth for
agents: [Editor launch](../../agents/editor-launch.md).

Use a launch to see the game as players get it, to test on a phone, and to change dials while it runs
([Live tuning](live-tuning.md)).

## Launch on this computer

1. Open the level you want to start in. Unsaved edits are included.
2. Open the **Output Log** tab. In the bar at its top, leave **Profile** on **Quick launch** and set
   **Launch:** to **Standalone**.
3. Select **Launch standalone**. The editor cooks the assets, builds the game with `cargo` and starts it.
   The first build compiles the engine too and takes much longer than later ones.
4. Follow the progress in the log. Its lines start with `[launch <number>]`, and the bar's status reads
   `standalone running` once the game is up.
5. Select **Stop launch** to end the game. Closing the editor ends it too.

One launch runs at a time.

## Launch bar controls

| Control | What it does |
|---|---|
| **Profile** | **Quick launch** uses the controls beside it. A saved profile replaces them. |
| **Launch:** | The target: Standalone, Android device, External program, iOS Simulator or iOS device. The iOS targets need a Mac with Xcode. |
| Device list and its refresh button | Picks the phone or simulator when more than one is connected. |
| **Stop launch** | Ends the running game and everything it started. |
| Overlay switches | Draw colliders, navigation paths, avoidance or redraw regions in the running game. They are not saved. |
| **Reload code**, **Auto reload code** | Rebuild the game code and load it into the running game. An external program has no code reload. |

If the bar shows "Platform check failed", open **Window ▸ Platforms** to see what is missing.

## Save a launch profile

1. Open **Window ▸ Launch Profiles** and select **New**.
2. Give it a **Name**, a **Target** and a **Build profile**, and choose how assets are cooked (incremental,
   full or skip).
3. Fill in what you need: the device to deploy to, the start level (a path under `assets/`), extra
   arguments (one per field), and profiling (off, the editor's profiler, or Tracy).
4. Select **Save**. The profile appears in the launch bar's **Profile** list.

Profiles are stored in `config/launch_profiles.ron`, so a team can share them.

## Start a program you already built

The **External program** target starts any program on this computer without cooking or building it, for
example a game a teammate sent you.

1. In **Launch Profiles**, make a profile with the target **External program**.
2. Set **Program** to the file to run. **Working directory** is the project folder when blank.
3. Add environment variables if the program needs them. The launch sets `REGIA_AGENT_DIR` itself.
4. Save it, pick it in the launch bar and launch.

If the program is a development build of a Regia game with the agent feature, [Live tuning](live-tuning.md)
finds it like any other launch.

See also: [Output log](output-log.md), [Play window](play-window.md), [Play-in-editor](play-in-editor.md),
[Live tuning](live-tuning.md).
