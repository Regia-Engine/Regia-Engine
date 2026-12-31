# 146 — Live tuning

Status: proposed (ADR-16389). Version placement: v0.9.6 (lead to confirm).

A game loads numbers that are already close. A developer then changes them while the game is running, in a dev build or in the editor, and writes the result back into the game data. This spec is the core those tools share. It draws no panel.

The look of a finished side panel (title, a changed count, the current context, preset buttons, group tabs, slider rows with a delta from the shipped value, a tick at the shipped value, end hints, footer actions, keyboard and gamepad) is an idea taken from a reference panel seen in a public video. Later changes draw it. This spec credits the idea only. No layout or code is copied. See `docs/provenance.md`.

## 1. Crate

`regia_tune` is a foundation crate. It does not depend on an ECS, a GPU, or a platform crate unless the `ecs` feature is on. Features:

| Feature | Default | What it adds |
|---|---|---|
| `dev` | no | Live editing stays on in a release build. Debug builds already allow it. |
| `ecs` | no | `TunePlugin` copies committed values onto resources and components. Links `bevy_ecs` only. |
| `lua` | no | `declare` and `get` for the script host. No scripting runtime. |

`Dial<T>` indexes a `Vec`. A read does not hash.

## 2. Dial model

`DialSpec` fields: `id` (dotted path, `vehicle.hover.accel`), `label`, `group`, `kind`, `unit`, `min`, `max`, `step`, `scale` (`Linear` or `Log`), `hint_low`, `hint_high`, `note`, `quick`.

Kinds: `F32`, `I32`, `Bool`, `Choice { labels }`, `Multiplier` (shown as `1.00x`).

Mapping, both scales: reject NaN and infinity; clamp into `min..=max`; snap to `step` with half-away-from-zero rounding; clamp again; narrow to the stored type; store `+0` for a negative zero. A log scale requires `min > 0` and `max > min`. Bool and choice ignore the range and the scale. A finite number outside the range is clamped by `normalize_value`. A NaN, an infinity, or a choice index past the labels is `tune_out_of_range`.

Caps: 4096 dials, id 128 bytes, label 64, group 32, note 512, 64 choice labels.

`group` is a free string. Games use `HOVER`, `PILOT`, `GUN`, `CAM`, `IMPACT`, `CTRL`, and `AI`. The crate does not enumerate them.

## 3. TuneSet

The set holds the shipped baseline and the live values.

`set(id, value, source)` only queues. The last queued write for an id replaces the earlier one. `apply_pending(tick)` commits the queue at a tick boundary, in queue order, and never mid-tick. A value that matches the live bits is dropped and is not journaled.

`get` and `read` return the committed live value. That is what a sim copies. `shown` returns the queued value when one is waiting, otherwise the live value. That is what a slider draws. `changed_count`, `changed_count_in`, `delta`, `delta_text`, and `norm_of` compare shown with shipped.

Every committed change is a journal row: tick, one wall-clock sample for the batch, id, old, new, source (`panel`, `editor`, `agent`, `lua`, `preset`, `net`). The same change is a `TuneEvent` without the wall clock, so a replay can store it. `generation` increases by one when a live value changes. `drain_events` hands the events to the caller. The journal and the undrained event log each keep at most 4096 rows.

`reset_id`, `reset_group`, and `reset_all` queue the shipped value. An unknown group resets nothing and returns `Ok(0)`.

`is_tuned` is true when a committed live value differs from shipped. A queued edit does not count until `apply_pending`. `tune_fingerprint` is `0` when nothing differs. Otherwise it is FNV-1a 64 over the differing dials, sorted by id: UTF-8 id, a zero byte, a kind byte (`1` f32, `2` i32, `3` bool, `4` choice, `5` multiplier), then the live payload in little-endian. A hash that lands on `0` is returned as `1`. A game can refuse an online session when `is_tuned` is true. This spec builds no netcode for that.

## 4. Tunable

`#[derive(Tunable)]` on a struct. `#[tune(group = "GUN", prefix = "weapon.sidearm")]` on the struct. `#[tune(label = "Bullet speed", min = 50.0, max = 1500.0, step = 10.0, unit = "m/s")]` on a field, or a bare `#[tune]` for a field that needs no key. Without `id`, the dial is the prefix and the field name (`type` for a raw `r#type`).

The trait is `dials`, `seed`, and `apply`. `apply` copies committed live values only. An ECS-free game calls `apply` after `generation` changes. With the `ecs` feature, `TunePlugin` and `apply_tunables(world, tick)` do that for resources and components. `apply` must not lock `SharedTune` (the apply call already holds it).

`seed` stores each field's current value as both shipped and live. A set built that way, with no `.tune.ron` loaded and no edits applied, matches the struct the game seeded, including a `Default`. `register_f32` and the other `register_*` calls also work after the set exists. A weapon number read from unit data at import is registered then, with that loaded number as the baseline, under an id such as `unit.sidearm.weapon.speed`. The dial overrides that loaded value.

## 5. Presets

A preset is a name, a note, a kind, and a partial value map. Kinds: `ShippedBaseline` (`baseline`), `Game` (`game`), `User` (`user`). The name `Shipped baseline` is always present and is never stored in the file. Applying it queues a reset of every dial that differs. Game presets and user presets are separate lists. Applying and saving are journaled as source `preset` when the queued values later commit. A user preset of the reserved name is `tune_preset_reserved`. An existing name is `tune_preset_exists`.

## 6. File `.tune.ron` v1

Registry name `tune`. In-file `format: "regia-tune"`, `version: 1`, extension `.tune.ron`. The text is hand-written, indent 4, trailing commas, a trailing newline, dials sorted by id, presets sorted by kind then name. Numbers use Rust `Display` and parse back to the same bits. Save and reload of the canonical text are byte-identical. See `docs/formats/live-tuning-v1.md`.

`save_as_shipped(path)` writes the live values, keeps a `.bak` of the previous file, writes atomically, then copies live onto shipped. `export_patch` writes only the dials that differ from shipped, plus user presets. `load_shipped` is allowed while editing is locked. It applies immediately, drops the pending queue, and is not journaled.

`allow_save_as_shipped` defaults to on. `set_allow_save_as_shipped(false)` makes `save_as_shipped` return `tune_shipped_pinned` and write nothing. `export_patch` and `export_patch_to(path)` still work. Both paths are arguments. Neither call picks a project directory. A game that keeps shipped numbers in code passes the player's dev-settings path to `export_patch_to`.

## 7. Editing lock

`TuneSet::live_edit` is on in a debug build and when the `dev` feature is on, and off in a shipping build. `set`, `reset`, preset apply, `save_user_preset`, `save_as_shipped`, and `import_patch` return `tune_editing_locked` when it is off. Values still load from data. `export_patch` does not require the lock. `set_context` is display state, not an edit.

## 8. Determinism

Changes land only in `apply_pending` and carry that tick. `TuneEvent` is the stream a replay or a dev session can record and re-apply. `regia_detsim::replay::InputLog` is a frozen det-state and has no side channel. This spec does not add a field to it. The follow-up hook is `InputLog::append` on `DetInputSim`: a later change records `TuneEvent` beside input, without mixing it into the det-state hash.

Nothing in this spec sends events over the network. The `net` source exists so that change can enqueue them later.

## 9. Agent methods

The game agent server, not an editor-only host. The game inserts `TuneSession` before play. A missing resource is an empty session so a coverage call still answers.

| Method | Permission | Result |
|---|---|---|
| `tune.list` | read | context, changed counts, every dial, shown value, live value, queued flag |
| `tune.get` | read | one dial |
| `tune.set` | play | queues one dial or a batch; does not apply |
| `tune.reset` | play | queues shipped values for an id, a group, or every dial |
| `tune.presets` | read | baseline, then game, then user |
| `tune.preset_apply` | play | queues the preset |
| `tune.preset_save` | play | stores a user preset of the live values |
| `tune.diff` | read | dials whose shown value differs from shipped |
| `tune.save` | play | `save_as_shipped` under the project root |
| `tune.journal` | read | the newest journal rows |

`tune.set` returns the generation unchanged. The sim applies on its tick. A batch is checked before any id is queued. Error codes are listed in `book/agents/live-tuning.md`.

## 10. Script host

Under `regia_script_lua`, `regia.tune.dial{...}` registers a dial and `regia.tune.get(id)` reads the committed live value. Registration is setup: it is allowed while editing is locked. The host shares one `TuneSet` across mods. `LuaMods::with_tune` installs it before any mod loads. A text over its limit (id 128 bytes, group 32, label and hints 64, unit 16, note 512) or a list of more than 64 labels is refused before it is copied. A `dial` call costs 128 instructions, a `get` 16.

## 11. Later changes

They use this crate and do not change it.

- Panel: `specs`, `shown`, `shipped`, `delta_text`, `norm_of`, `changed_count`, `changed_count_in`, `groups`, `presets`, `context`, `set`, `apply_preset`, `reset_*`, `is_tuned`, `tune_fingerprint`, `allow_save_as_shipped`.
- Editor dock and save-back: the same reads, plus `save_as_shipped`, `export_patch`, `export_patch_to`, `load_shipped_path`, `set_allow_save_as_shipped`.
- Built-in dial sets: `DialSpec`, `Tunable`, `register_*` (including after `seed`, with the loaded value as the baseline), `seed`, and game presets in the file.
- Dev sessions: `drain_events` and `TuneEvent`. `is_tuned` and `tune_fingerprint` are the offline marker. This spec builds no transport.

## 12. Non-goals

No panel, no editor dock, no built-in vehicle or weapon dial pack, no network transport, no change to the frozen input log.

## 13. In-game panel

The panel is `regia_ui` (ADR-16413). This crate stays unchanged. The panel queues with `set` and the sim commits with `apply_pending`. `LiveDials` is the shared registry. Agent methods `tune.panel_open`, `tune.panel_close`, and `tune.panel_state` are on `book/agents/live-tuning.md`. Default group order is HOVER, PILOT, CAM, CTRL, GUN, IMPACT, AI, and a game may replace it.
