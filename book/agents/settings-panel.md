# Settings panel

The in-game settings panel (ADR-16502) is a runtime UI any game can open. It reads and writes
settings the engine already has: a quality tier, graphics overlays, light and time of day, water,
sound, and look controls. A mood is a named bundle of light, fog and colour. Games register extra
tabs and may offer a sandbox toggle. Each game keeps its own file.

`SettingsPanelPlugin` is opt-in. `UiPlugin` does not install it. The panel stays closed until the
game calls `SettingsPanel::open`.

Labels use the Geist family. Numbers use JetBrains Mono. Keyboard, mouse, gamepad and touch share
one focus order.

## Methods

| Method | Permission | What it does |
|---|---|---|
| `settings.list_tabs` | read | List tabs and moods. Inserts a default panel when the world has none. |
| `settings.apply_preset` | edit_scene | Apply a quality tier or a mood. Does not insert a panel. |
| `settings.get` | read | `path` `panel` or `panel.<field>` reads the panel. Other paths stay on `GameSettings`. |
| `settings.set` | edit_scene | The same paths write one panel field. `dry_run` returns before and after and writes nothing. |

An extension whose id is `panel` wins over the panel path. `settings.get` and `settings.set` try
the extension first.

## `settings.list_tabs`

```text
settings.list_tabs
→ { "game_id": "default", "active_tab": "quality", "sandbox_offered": false, "sandbox": false,
    "tabs": [ { "id": "quality", "title": "Quality", "builtin": true } ],
    "moods": [ { "id": "clear_noon", "name": "Clear noon" } ] }
```

Builtin tab ids are `quality`, `graphics`, `light`, `water`, `sound` and `controls`. Builtin mood
ids are `clear_noon`, `dawn`, `golden`, `dusk`, `night` and `overcast`. A game may register more.
The call takes no parameters.

## `settings.apply_preset`

`kind` is `quality` or `mood`. `id` is a quality tier name or a mood id.

```json
{ "kind": "mood", "id": "clear_noon" }
→ { "kind": "mood", "id": "clear_noon", "applied": true,
    "panel": { "kind": "mood", "id": "clear_noon", "quality_tier": null, "active_mood": "clear_noon",
               "light": { "hour": 12.0 } } }

{ "kind": "quality", "id": "Ultra" }
→ { "kind": "quality", "id": "Ultra", "applied": true, "panel": { "quality_tier": "Ultra" } }
```

Quality names are the engine's tier names: `MobileLow`, `MobileHigh`, `Deck`, `Low`, `Medium`,
`High`, `Ultra`, `VeryLow`. Matching ignores case and `_` or `-`. Applying a tier clears the
graphics overlays that the tier replaces (render scale, bloom, anti-aliasing, SSAO, auto exposure,
volumetric fog, GI look) and leaves exposure, vsync and the frame cap. The next publish fills the
cleared fields from the tier that was just applied.

Reading quality back through the render preset cannot tell `Medium` from `High`, or `VeryLow` from
`Low`. Set the tier by name when the distinction matters.

## Panel paths

`settings.get` of `panel` returns the document. `settings.set` of the whole document is refused:
set one field.

| Path | Value |
|---|---|
| `panel.quality.tier` | quality tier name |
| `panel.graphics.render_scale` | number from 0.25 to 1 |
| `panel.graphics.bloom` | bool |
| `panel.graphics.anti_aliasing` | `none`, `msaa4x`, `fxaa`, `taa`, `smaa` |
| `panel.graphics.ssao` | `off`, `half_res`, `gtao_half`, `gtao_full` |
| `panel.graphics.auto_exposure` | bool |
| `panel.graphics.volumetric_fog` | bool (froxel fog on the render profile) |
| `panel.graphics.gi_look` | `profile`, `balanced`, `depth`, `baked` |
| `panel.graphics.exposure_ev` | finite number |
| `panel.graphics.vsync` | bool |
| `panel.graphics.frame_cap` | `null` or `"uncapped"`, or a whole number of at least 1 |
| `panel.light.hour` | number; wrapped into 0..24 |
| `panel.light.day_of_year` | whole number from 1 to 365 |
| `panel.light.latitude_deg` | number from -89 to 89 |
| `panel.light.fog_enabled` | bool (analytic fog, not the froxel flag) |
| `panel.light.fog_density` | finite number, zero or more |
| `panel.light.fog_color` | three finite numbers `[r, g, b]` |
| `panel.light.white_balance_kelvin` | number from 1667 to 25000 |
| `panel.light.tint` | number from -1 to 1 |
| `panel.water.enabled` | bool |
| `panel.water.tier` | `auto`, `low`, `high`, `ultra` |
| `panel.water.ocean_draw` | bool |
| `panel.water.underwater` | bool |
| `panel.water.shore` | bool |
| `panel.water.wake` | bool |
| `panel.water.dry_half_life_s` | Seconds, 0 or more; 0 turns the dry-off of wet objects off ([water](water.md)) |
| `panel.sound.master` | number from 0 to 1 (also `music`, `sfx`, `voice`, `ambience`) |
| `panel.sound.mute_master` | bool (also `mute_music`, `mute_sfx`, `mute_voice`, `mute_ambience`) |
| `panel.controls.sensitivity` | finite number |
| `panel.controls.invert_y` | bool |
| `panel.sandbox` | bool |
| `panel.active_tab` | tab id |
| `panel.active_mood` | mood id, or `null` to clear it |
| `panel.extra.<tab>.<control>` | the value the game registered for that control |

`settings.set` of `panel.light.fog_color.0`, `.1` or `.2` writes one channel. `settings.get` reads
the colour as the three-number array on `panel.light.fog_color`.

Volumes, render scale, kelvin, tint, day, latitude and fog density are rejected when they fall
outside the range above. They are not clamped on set. Hour wraps. Frame cap `0` and a non-whole
number are rejected. There is no upper cap other than a 32-bit whole number.

The on-screen sliders use a narrower range for exposure (-8 to 8), look sensitivity (0.1 to 5),
fog colour (0 to 1) and the frame-cap choices (uncapped, 30, 40, 60, 120, 144, 240). A value set
through the agent stays stored until the player moves that slider.

## Where a write lands

Quality and graphics overlays land on `RenderSettings`. Light, fog and colour land on `RenderSettings`
and `TimeOfDay`. The publish runs in `Last`, after the settings plugin rebuilds a preset, and once
more on the next frame so the overlay survives that rebuild.

Sound, vsync, frame cap and look sensitivity land on `GameSettings` when that resource is present.
Sound also moves the live audio buses when `Audio` is present. Water lands on `WaterSettings` when
that resource is present. Absent resources are skipped; the document still stores the value.

The panel does not set resolution or fullscreen. Rebinding stays on the existing rebind panel: the
controls tab asks the game to open it and writes no binding.

Sandbox and extra tabs have no engine system. The game reads them. Dig and push stay in the demo.

On a native build the document is `{game_id}.panel.ron` (version 1) under the directory the game
sets. The game id is 1 to 64 characters from letters, digits, `_` and `-`. The write is a synced temp
file plus rename. While a slider moves, the file is written about twice a second and once more when
the slider stops. A save that fails is logged once and tried again about every two seconds until it
lands; the edits stay in the panel meanwhile. Opening the panel does not write a file. On wasm the document stays in memory.

Switching games saves the current document's unsaved edits and loads the other. A file the panel has
not loaded is never replaced: until the game switches to it, saves of that game are refused, and
edits made before the load are dropped. A file that cannot be read is reported as `settings_io` and
kept. Tab definitions and mood
definitions are registered again each boot. The file keeps values, the active mood id, the sandbox
flag, and the builtin sections.

## Errors

| Code | When |
|---|---|
| `settings_no_panel` | `settings.apply_preset`, or a panel `settings.get` / `settings.set`, and the world has no panel. `settings.list_tabs` inserts one instead. |
| `settings_unknown_tab` | The tab id is not builtin and not registered. |
| `settings_unknown_field` | The path is not a panel field. |
| `settings_bad_value` | The value has the wrong shape, or a number the field refuses, or the call tried to set the whole document. |
| `settings_unknown_preset` | `kind` `quality` or `mood` named a tier or mood that is not registered. |
| `settings_bad_params` | `kind` or `id` is missing, or `kind` is not `quality` or `mood`. |
| `settings_bad_game_id` | The game id cannot be a file name. |
| `settings_io` | The per-game file could not be read or written. |

`settings_no_panel`, `settings_unknown_tab`, `settings_unknown_field` and `settings_unknown_preset`
use JSON-RPC not-found (`-32001`). `settings_bad_value`, `settings_bad_params` and
`settings_bad_game_id` use invalid params (`-32602`). `settings_io` uses internal error (`-32603`).
