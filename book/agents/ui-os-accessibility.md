# OS accessibility settings (agents)

ADR-16831. The engine follows three settings of the operating system while it runs: high contrast, text size and
reduced motion. A change applies in the next frame, without a restart. Two methods read the settings in force and
simulate a change, so a test does not have to touch the machine it runs on:

- `ui.os_accessibility` for the game's UI,
- `editor.os_accessibility` for the editor's own windows.

They are separate on purpose: game UI shown in the editor does not change with the developer's OS settings.

## What each OS reports

| OS | High contrast | Text size | Reduced motion |
|---|---|---|---|
| Linux | The desktop portal's contrast setting | The desktop's text scaling factor. Not reported on X11 when the desktop already put it into the window scale | The desktop's animation setting |
| Windows | High contrast themes | The text size slider | The animation effects switch |
| macOS | Increase contrast | Not reported: macOS has no system-wide text size | Reduce motion |
| Android | Not reported | Font size | Remove animations (animator duration scale 0) |
| iOS, web | Not reported yet | Not reported yet | Not reported yet |

A value that is not reported is `null` and changes nothing. A headless app never asks the OS, so everything is `null`
until something is simulated.

## Whose setting wins

**In a game** the player's choice and the OS setting are combined. High contrast and reduced motion are on when either
asks for them. The two text sizes multiply, within 0.5 to 3.0. The player's stored choices are not rewritten. Set
`GameSettings.accessibility.follow_os` to `false` to leave the OS out and use only the player's choices:

```json
{"method": "settings.set", "params": {"path": "accessibility.follow_os", "value": false}}
```

**In the editor** `appearance.theme`, `appearance.text_scale` and `appearance.reduced_motion` follow the OS until they
are set. A set preference wins, also when it is set to its default (`false` overrides an OS that asks for reduced
motion). `editor.prefs_reset` returns to the OS value. OS high contrast wears the `high-contrast` theme. The OS text
size is held to the preference's range, 0.8 to 2.0.

## Methods

- `ui.os_accessibility { simulate?, clear? }`. With no parameters it only reports. Mutating; permission `edit_scene`.
  Returns `{ os, reported, simulated, follow_os, player, effective }`.
- `editor.os_accessibility { simulate?, clear? }`. The same for the editor's windows. Mutating; permission `edit_scene`.
  Returns `{ os, reported, simulated, prefs }`.

| Parameter | Meaning |
|---|---|
| `simulate` | `{ high_contrast?, text_scale?, reduced_motion? }`: OS settings to act on in place of the real ones. `text_scale` is 0.25 to 10. A field left out or `null` counts as not reported. Each call replaces the whole simulation. |
| `clear` | `true` ends the simulation and goes back to what the OS reports. |

| Result | Meaning |
|---|---|
| `os` | The OS settings acted on: the simulated ones while there are any, else the reported ones |
| `reported` | What the OS itself last said |
| `simulated` | Whether a simulation is running |
| `follow_os` | Whether the game follows the OS (`ui.os_accessibility`) |
| `player` | The player's own choices (`ui.os_accessibility`) |
| `effective` | The settings in force after combining the two (`ui.os_accessibility`) |
| `prefs` | For each of the three preferences, `override` (the user's value, `null` when unset), `effective` and `source`: `user`, `os` or `default` (`editor.os_accessibility`) |

A simulated change runs through the same code as a real one. Read the effect a frame later with
[`ui.accessibility`](ui-accessibility.md), [`ui.theme_mode`](ui-theme-switch.md) or a screenshot.

```json
{"method": "ui.os_accessibility", "params": {"simulate": {"high_contrast": true, "text_scale": 1.25}}}
{"method": "ui.os_accessibility", "params": {"clear": true}}
{"method": "editor.os_accessibility", "params": {"simulate": {"reduced_motion": true}}}
```

## In Rust

`OsAccessibility` (resource) holds the settings; read `current()`. `OsAccessibilityChanged` (message) is written when
they change. `regia_platform::simulate_os_accessibility(world, Some(settings))` simulates a change in a test, and
`regia_ui::EffectiveAccessibility::of(world)` gives the settings in force for the UI.

## Errors

| Code | Meaning |
|---|---|
| `bad_os_accessibility` | `simulate` or `clear` has the wrong type, `simulate` names an unknown field, `text_scale` is outside 0.25 to 10, or both parameters were passed. Nothing changed. |
