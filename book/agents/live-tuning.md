# Live tuning

`tune.*` reads and queues live dials (ADR-16389, spec 146). The page for people is [Live tuning](../user-guide/editor-guide/live-tuning.md). The game inserts `TuneSession` before play, and the built-in character and camera plugins add their own shared dial set by themselves. A missing session is empty, so these methods still answer. `tune.set` queues. The sim commits the queue in `apply_pending` on the next tick. `value` in a read is the shown value (queued when one is waiting, otherwise live). `live` is the committed value.

Write methods need play permission: `tune.set`, `tune.reset`, `tune.preset_apply`, `tune.preset_save`, `tune.save`, `tune.ab_record`. The others need read permission.

When the world also holds `SharedTune`, these methods read and write that set. `TuneSession` is used only when `SharedTune` is absent. The two sets are different objects.

## tune.list

```json
{ "method": "tune.list", "params": {} }
```

```json
{ "result": { "context": "", "changed": 0, "groups": [], "dials": [], "live_edit": true, "allow_save_as_shipped": true, "tuned": false, "fingerprint": 0, "generation": 0 } }
```

A dial row has `id`, `label`, `group`, `kind`, `unit`, `min`, `max`, `step`, `scale`, `hint_low`, `hint_high`, `note`, `quick`, `value`, `shipped`, `live`, `queued`, `norm`, `delta_text`, and `labels`. A group row has `name` and `changed`. `group` is a free string. Games use `HOVER`, `PILOT`, `GUN`, `CAM`, `IMPACT`, `CTRL`, and `AI`. `tuned` is true when a committed live value differs from shipped. A queued edit does not set it. `fingerprint` is `0` when `tuned` is false, and otherwise a stable hash of those committed values. `allow_save_as_shipped` is false when `tune.save` must not replace the baseline.

## tune.get

`id` is the dial id.

```json
{ "method": "tune.get", "params": { "id": "weapon.sidearm.speed" } }
```

```json
{ "result": { "id": "weapon.sidearm.speed", "value": 100, "shipped": 100, "live": 100, "queued": false, "norm": 0.0, "delta_text": "0 m/s", "unit": "m/s", "kind": "f32" } }
```

## tune.set

Pass `id` and `value`, or `changes` as a list of `{ "id", "value" }`. Do not pass both. `source` is `panel`, `editor`, `agent`, `lua`, `preset`, or `net`. The default is `agent`. A number outside the range is clamped. `{}` is `tune_bad_params`.

```json
{ "method": "tune.set", "params": { "id": "weapon.sidearm.speed", "value": 400, "source": "agent" } }
```

```json
{ "result": { "queued": 1, "generation": 0, "pending": 1 } }
```

`generation` stays put until `apply_pending`. `queued` counts accepted writes. `pending` is the queue length after the call.

## tune.reset

Pass one of `id`, `group`, or `"all": true`. `{}` resets every dial. More than one selector is `tune_bad_params`. An unknown group queues nothing.

```json
{ "method": "tune.reset", "params": { "group": "GUN" } }
```

```json
{ "result": { "reset": 1, "generation": 0 } }
```

`all` resets every dial:

```json
{ "method": "tune.reset", "params": { "all": true } }
```

```json
{ "result": { "reset": 0, "generation": 0 } }
```

## tune.presets

```json
{ "method": "tune.presets", "params": {} }
```

```json
{ "result": { "presets": [{ "name": "Shipped baseline", "kind": "baseline", "note": "" }] } }
```

## tune.preset_apply

`name` selects the preset. `Shipped baseline` queues a reset.

```json
{ "method": "tune.preset_apply", "params": { "name": "Shipped baseline" } }
```

```json
{ "result": { "name": "Shipped baseline", "queued": 0 } }
```

## tune.preset_save

`name` is required. `note` is an optional string. `only_changed` keeps dials that differ from shipped. The kind is always `user`.

```json
{ "method": "tune.preset_save", "params": { "name": "arcade", "note": "snappier", "only_changed": false } }
```

```json
{ "result": { "name": "arcade", "kind": "user" } }
```

## tune.diff

```json
{ "method": "tune.diff", "params": {} }
```

```json
{ "result": { "changed": [{ "id": "weapon.sidearm.speed", "shipped": 100, "value": 400, "delta_text": "+300 m/s" }] } }
```

## tune.save

`path` follows the project-relative rule of [Request paths](safety.md#request-paths): a path that leaves the project,
through a link too, is `F0002` with `path_outside_project`.

`path` is a project-relative path that ends in `.tune.ron`. `{}` is `tune_bad_params` and writes nothing. A path with `..` is refused before any write. `backup` is `path` plus `.bak` when a previous file was kept, otherwise null. When the set has `allow_save_as_shipped` false, the call returns `tune_shipped_pinned` and writes nothing. A patch for that set is `export_patch_to` on `TuneSet`, and the path is the one the caller passes.

```json
{ "method": "tune.save", "params": { "path": "sidearm.tune.ron" } }
```

```json
{ "result": { "path": "sidearm.tune.ron", "backup": null } }
```

## tune.journal

`limit` defaults to 50 and is an integer from 1 to 4096. `{}` returns the newest 50 rows.

```json
{ "method": "tune.journal", "params": { "limit": 50 } }
```

```json
{ "result": { "entries": [{ "tick": 3, "wall_unix_ms": 0, "id": "weapon.sidearm.speed", "old": 100, "new": 400, "source": "agent" }] } }
```

## Errors

| Code | When |
|---|---|
| `tune_bad_params` | A required field is missing, a selector is duplicated, or `path` is empty, absolute, or not a `.tune.ron` path. |
| `tune_unknown_id` | No dial has that id. |
| `tune_kind_mismatch` | The JSON value is not the dial's kind. |
| `tune_editing_locked` | Live editing is off, which is the default in a game built without debug assertions (`--release`). Reads and `tune.diff` still work. Files still load. The `dev` feature of `regia_tune` or `TuneSet::with_live_edit(true)` turns it on in such a build. |
| `tune_out_of_range` | The value is not finite, or a choice index or label is not in the list. A finite number outside `min..=max` is clamped, not refused. |
| `tune_preset_unknown` | `tune.preset_apply` has no preset of that name. |
| `tune_preset_reserved` | `tune.preset_save` used the name `Shipped baseline`. |
| `tune_preset_exists` | That user or game name is already stored, or the same name is in both lists. |
| `tune_format` | The preset name or note is empty or too long. |
| `tune_io` | `tune.save` or `tune.ab_record` could not write its file, or no project directory is set. |
| `tune_ab_scenario` | `tune.ab_record` names a scenario that is not built in. |
| `tune_ab_feel` | The scenario did not record, or the two recordings could not be compared. |
| `tune_duplicate_id` | A dial id was registered twice. No `tune.*` method registers dials; scripts use `regia.tune.dial`. |
| `tune_shipped_pinned` | `tune.save` is refused because this set keeps its shipped baseline. |

## Script host

`regia.tune.dial{ id, group, kind, value, min, max, step, unit, label, scale, hint_low, hint_high, note, quick, labels }` registers a dial. `kind` is `f32`, `i32`, `bool`, `choice`, or `multiplier`. `regia.tune.get(id)` reads the committed live value. Registration is allowed while editing is locked. `min` and `max` default to `0` and `1`, so a value outside that span must pass both. Limits: `id` 128 bytes, `group` 32, `label`, `hint_low`, `hint_high` and each entry of `labels` 64, `unit` 16, `note` 512, and 64 `labels`. A `dial` call costs 128 instructions of the mod's budget and a `get` 16.

## tune.ab_record

`scenario` is one of `hover-accel`, `hover-coast`, `hover-turn`, `car-accel`, `car-skidpad`, `car-bump-strip`. `seconds` is a finite number above 0. The call commits the dial queue, runs that scenario on the shipped values, then on the live values, and compares them. The recording length is the scenario's own length (`scenario_seconds`). `seconds` is the caller's budget and does not slice the recording.

The method writes `{scenario}-shipped.feelrec`, `{scenario}-live.feelrec`, and `{scenario}-ab.txt` in the project directory. Each channel row has `name`, `max_abs_err`, and `pass`. A channel moves when `max_abs_err` is above 0. The compare uses a zero allowance, so a moved channel has `pass` false while still appearing in the list.

```json
{ "method": "tune.ab_record", "params": { "scenario": "hover-accel", "seconds": 1 } }
```

```json
{ "result": { "scenario": "hover-accel", "seconds": 1, "scenario_seconds": 6, "channels": [{ "name": "speed", "max_abs_err": 1.5, "pass": false }], "shipped": "hover-accel-shipped.feelrec", "live": "hover-accel-live.feelrec", "report": "hover-accel-ab.txt" } }
```

An unknown scenario is `tune_ab_scenario` and writes nothing. A feel or compare failure is `tune_ab_feel`. A missing project directory, or a write that fails, is `tune_io`. `{}` is `tune_bad_params`.

## Editor dock

The Live Tuning dock (`editor.tune_*`, ADR-16404) calls the running game. A launch, a device session, a separate play process, or an attached agent directory is a source. When one remote source is running, the dock uses it. Pass `runtime` (a remote source id) when several are running. `editor.tune_attach` takes `dir` (the agent directory) and an optional `label`, stores that source on the dock, and does not change the inspector's selected world.

`editor.tune_list` takes optional `runtime` and `open`. `open` true shows the dock. With no game, that call returns empty dials, `error` `tune_no_game`, and `note` "No running game is attached." Without `open`, the same situation is an error, so a script can poll. The list uses the game's `tune.list` fields. Group tabs are ordered HOVER, PILOT, CAM, CTRL, GUN, IMPACT, AI, then any other name.

`editor.tune_set` takes `id`, `value`, and optional `runtime`. It queues `tune.set` with source `editor`. The game commits on its next tick. `editor.tune_reset` takes optional `id`, `group`, `all`, and `runtime`. Pass only one of `id`, `group`, or `all`. Omitting all three resets every dial. The game records that reset as source `agent`.

`editor.tune_diff` takes optional `runtime` and returns `rows` of `id`, `shipped`, `value`, and `delta_text`. When `allow_save_as_shipped` is false, `shipped_in_code` is true and `note` is "Shipped values live in code."

`editor.tune_export` takes `path` and optional `runtime`. `path` ends in `.tune.ron` and may be absolute. The file is a patch of shown values that differ from shipped. `editor.tune_save` takes the same `path` and `runtime`. It rewrites that file as the new shipped baseline and records one undo step that restores the previous bytes. When the game's `allow_save_as_shipped` is false, it returns `tune_shipped_pinned` and writes nothing.

`editor.tune_preset_save` takes `name`, optional `note`, optional `only_changed`, and optional `runtime`. It forwards those to `tune.preset_save`. `editor.tune_journal` takes optional `limit` and `runtime` and returns the game's journal rows.

```text
editor.tune_attach { "dir": "/path/to/game/.regia/agent" }
editor.tune_list { "open": true }
editor.tune_set { "id": "hover.lift", "value": 1.2 }
editor.tune_reset { "id": "hover.lift" }
editor.tune_diff
editor.tune_export { "path": "tuning/hover.tune.ron" }
editor.tune_save { "path": "config/hover.tune.ron" }
editor.tune_preset_save { "name": "floaty" }
editor.tune_journal { "limit": 20 }
```

| Code | When |
|---|---|
| `tune_no_game` | No remote source has an agent directory, or the chosen `runtime` is gone. |
| `tune_ambiguous_source` | More than one remote source is running and `runtime` was omitted. |
| `tune_no_endpoint` | The agent directory has no readable endpoint. |
| `tune_bad_params` | A required field is missing, or `path` is empty or does not end in `.tune.ron`. |
| `tune_shipped_pinned` | `editor.tune_save` was asked to rewrite a baseline the game keeps in code. |

`editor.tune_pin` stores a reflected field, a Lua number or bool, or a settings path as a user preset in an editor-owned `.tune.ron`. There is no second file format. Parameters: id, label, target, widget, guid, component, path, min, max, step, unit, value, file. `target` is `field`, `lua`, or `setting`. `widget` is `slider` or `toggle`. `guid` and `component` name the entity and the component or script declaration. `path` is the reflect path, the script property, or the settings path. `file` is that pin file. The default is `config/live_pins.tune.ron` under the open project. The same target returns `{ id, existing: true }`.

`editor.tune_unpin` takes id and an optional file. It removes the pin and rewrites the pin file. The component value stays.

`editor.tune_pins` takes an optional file and returns `file`, `pins`, and `journal`. Each journal row has step, id, old, new, and from.

`editor.tune_pin_set` takes id, value, and an optional file. In edit mode the component write is one undo step and the saved baseline stays. In play the edit world stays and the value is queued onto the play world.

`editor.tune_pin_keep` takes an optional file. That file is the session patch path, not the pin file. The call queues a copy and returns `{ queued: true }` while play is running. When play is stopped it returns `tune_not_playing`. `tune_nothing_to_keep` names a keep that finds no difference. The dock toast in that case is "nothing to keep", and play stays running.

The first Stop while pins or a tuned game differ from the edit world leaves play running and opens the dock. Keep copies those differences onto the edit world as one undo step. A second Stop discards them. Starting play again, or a panic stop, also discards unsaved play-pin changes. The default keeps nothing.

```text
editor.tune_pin { "id": "sun.lux", "label": "Sun", "target": "setting", "widget": "slider", "path": "light.sun_lux", "min": 0.0, "max": 120000.0, "step": 100.0 }
editor.tune_pins
editor.tune_pin_set { "id": "sun.lux", "value": 80000.0 }
editor.tune_pin_keep
editor.tune_unpin { "id": "sun.lux" }
```

| Code | When |
|---|---|
| `tune_bad_target` | The component, script property, or settings path is not on that entity or resource. |
| `tune_type_mismatch` | The field is not an f32, f64, i32, or bool, or the widget does not match the type. |
| `tune_entity_missing` | No entity has that guid. |
| `tune_not_playing` | `editor.tune_pin_keep` ran while play was stopped. |
| `tune_nothing_to_keep` | A keep found no pin difference and the play session was not tuned. |

## tune.panel_open

Opens the in-game panel. `params` is `null` or an object. `tab` is a group name. When the set has dials and `tab` is not one of them, the call returns `tune_bad_params` and the panel stays as it was. An empty set stores `tab` and still opens. `pass_through` asks the panel to leave the sticks with the game. A `true` value on `TunePanelConfig.pass_through` stays in effect when this field is `false`. The call needs play permission. It does not commit the queue.

```json
{ "method": "tune.panel_open", "params": { "tab": "GUN", "pass_through": false } }
```

```json
{ "result": { "open": true, "tab": "GUN", "selected": "weapon.sidearm.speed", "compare_held": false, "tuned": false, "pass_through": false, "changed": 0 } }
```

## tune.panel_close

Releases a held compare (the values from before compare are queued again), then closes the panel. The last tab and selection stay. `params` is `null` or an object. The call needs play permission.

```json
{ "method": "tune.panel_close", "params": null }
```

## tune.panel_state

Reads the panel, including when it is closed. `tuned` is true when a committed value differs from shipped. `pass_through` is the effective flag: the panel flag or the config flag. `changed` counts shown differences. `params` is `null` or an object. The call needs read permission.

```json
{ "method": "tune.panel_state", "params": {} }
```

`tune.panel_open`, `tune.panel_close`, and `tune.panel_state` return `tune_bad_params` when `params` is not `null` or an object.

## Shared registry

Insert `regia_ui::LiveDials` with the game's `TuneSet`. The panel and every `tune.*` method lock that value. When it is absent, `tune.*` keeps using `TuneSession` and the on-screen panel stays closed.

## play.expect

`{ "predicate": "tune.value", "id", "value" }` reads the committed value (`TuneSet::get`). A queued edit does not satisfy it. The sim calls `apply_pending`. `value` is a number for an f32, i32, multiplier, or choice index, and a boolean for a bool dial. A missing dial makes the assertion fail. A missing `id` or `value` makes the condition broken.

## In-game panel

The panel is a right-hand column in `regia_ui`. It queues with `TuneSet::set` and does not call `apply_pending`. It does not pause the game. While it is open, the sources it uses do not reach gameplay, including in the menu context. Pass-through leaves the sticks with the game. Hold-to-compare queues the shipped values while the chord is held and queues the previous values on release. Both changes commit only when the sim applies the queue. Save patch calls `export_patch_to` on `TunePanelConfig.patch_path` when that path is set. Save as shipped is offered only when `allow_save_as_shipped` is true and `shipped_path` is set. Game footer buttons are `TuneAction` values. The panel sends `TuneActionFired` and does not run game code.

`TunePanelConfig.open_key` and `TunePanelConfig.open_gamepad_hold` both default to nothing, so F8 and a held D-pad down do not open the panel. A game that wants those chords sets `open_key` to `KeyCode::new("F8")` and `open_gamepad_hold` to `TunePanelGamepadHold::DPAD_DOWN` (D-pad down for 18 frames). East still closes an open panel. While the panel is open it hides the inputs it is using, including a key the game opted into, whichever call opened it.

A game command uses the same open and close path as `tune.panel_open` and `tune.panel_close`. `LiveDials::lock` returns the set and recovers a poisoned mutex:

<!-- ignore-reason: fragment of a game command system operating on an existing world -->
```rust,ignore
let config = world.resource::<TunePanelConfig>().clone();
let mut panel = world.resource::<TunePanel>().clone();
{
    let mut set = world.resource::<LiveDials>().lock();
    panel.toggle(&mut set, &config);
}
world.insert_resource(panel);
```

`TunePanel::open`, `close`, `toggle`, and `is_open` are that path. `tune.panel_state` then reports `open` from the same resource.

Dials change the simulation, so a networked game should allow opening the panel only in single player or for the host of a local server, never for a client of a remote server. That is the game's rule; the engine does not enforce it.

## Built-in IMPACT and AI packs

These packs seed from the engine defaults (ADR-16506). An unchanged set applies nothing. Crowd, steering, shock, and cadence are not components: call `apply`, then step. The lockstep step does not read the set.

| Prefix | Group | Value |
| --- | --- | --- |
| `impact.rumble` | IMPACT | Vehicle feedback map: torque deadband and full scale, jolt threshold, full scale, and fade, strength, request time |
| `impact.shock` | IMPACT | Blast-shock law: energy, speed, reference distance, max amplitude, duration. Wobble rate and falloff stay on `camera.shake`. The shock pack is in the client build, because `ShockShake` is |
| `ai.nav` | AI | Navigation agent radius, height, max speed, acceleration, avoidance priority, time horizon. Steering does not read height or avoidance priority |
| `ai.crowd` | AI | Crowd radius, height, speed, acceleration, query range, shortcut range, separation weight, and the four behaviour switches. The link filter is not a dial |
| `ai.steer` | AI | Velocity-planner weights, horizon, divisions, rings, and depth |
| `ai.sense` | AI | Sight, hearing, lose cone, and touch. Team is not a dial |
| `ai.budget` | AI | Sight interval, sight checks per tick, touch interval, damage full strength, detection threshold. Half-lives and counters are not dials |
| `ai.cadence` | AI | Decide period and sight period. The phase rule, the per-tick cap, and the tier list are not dials. `AiSchedule::DECISION_TICKS` stays 10 |

`impact.shock.frequency_hz` is not a dial. A named `impact` camera shake stays on the CAM shake pack.
