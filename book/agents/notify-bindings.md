# Animation notify bindings

A notify map routes existing clip and montage notifies to sound, VFX, decals, camera
shakes, or authoritative gameplay events. It is a separate `.notifymap.ron` file
([format](../../docs/formats/notify-map.md), ADR-11403); animation assets stay unchanged.

`regia::DefaultPlugins` and the dedicated-server simulation plugins install
`NotifyBindingsPlugin`. Custom hosts add it from `regia_framework::notify_bindings`.
Register maps in `NotifyMaps`, put `NotifyBindings { map }` on the emitting rig
(entity from `anim.list`), or set
`NotifyMaps::default`. Agent edits install the resulting map as well as saving it.
Both `NotifyBindings` and `NotifyLod` are reflected components, editable through
the inspector and existing scene methods. For a per-character map selection:

```json
{"method":"scene.add_component","params":{"entity":4294967310,"component":"NotifyBindings","value":{"map":"anim/hero.notifymap.ron"}}}
```

`anim.notify_map_edit` with `load` loads an existing file; `set_default` loads it and
selects it as the project default. Hosts can also build maps in Rust.

## Methods

| Method | Parameters and result |
|---|---|
| `anim.notify_map_get` | Optional `asset` (project-relative `.notifymap.ron`). Without it: loaded `maps` and `default`. With it: `map`, `ron`, `asset`; reads a loaded map, else the file. |
| `anim.notify_map_edit` | `asset`, `edit`, optional `dry_run`. Validates a copy; saves atomically and installs only after the write succeeds. Returns `map`, `saved`, `undo_depth`. |
| `anim.notify_log` | Optional `entity` (entity bits), `frames` (0..120, default 60). Returns `frame`, `log`, `stats`. Maximum 512 row outcomes. |

```json
{"method":"anim.notify_map_edit","params":{"asset":"anim/hero.notifymap.ron","edit":{"op":"set","ron":"(format_version:1,rows:[(match:\"Swing*\",action:Sound(event:\"sword_whoosh\",bus:None))])"}}}
{"method":"anim.notify_map_edit","params":{"asset":"anim/hero.notifymap.ron","edit":{"op":"set_default"}}}
{"method":"anim.notify_log","params":{"entity":4294967310,"frames":60}}
```

Edits: `set { ron }`, `add_row { row }`, `set_row { index, row }`,
`remove_row { index }`, `undo`, `load`, `set_default`. Row indices are zero based.
Edits retain 16 snapshots per asset, restoring exact file text, loaded-map state and
project default selection. `load` and `set_default` change runtime selection and are
undoable without writing the file. `set` and `undo` do not read the current file, so
they repair a `.notifymap.ron` that another writer left unparsable; the row edits,
`load` and `set_default` reject such a file with `notify_map_invalid`. `dry_run` changes neither file,
selection, runtime map, nor undo history. Invalid rows leave the file and history
unchanged. Parent directories are created on save. Paths are confined to the project,
including symlink resolution; `assets` permission is required for edits. Temporary files use exclusive creation and rename.

JSON rows use externally tagged action objects, for example:

```json
{"match":"Swing*","action":{"Vfx":{"system":"sword_trail","attach":true}},"socket":"hand_r","offset":[0,0,0],"cooldown":0.1,"max_distance":40,"lod_max":1}
```

Patterns are exact or have one trailing `*`, case sensitive. All matching rows run in
file order. `socket` names a skeleton bone; offset follows that bone's orientation
and scale. An attached VFX instance follows it each presentation frame and stops
when the source disappears. Non-attached instances stay at their spawn position.
Unknown sockets are `unavailable`; they do not silently spawn at the rig origin.

Sound names resolve registered `SoundAssets`, then cues. `bus` overrides routing
for this play only, for either a registered sound or a cue; the cue's authored
routing, variation, filters, cooldown and concurrency rules remain intact.
`Sound(event: "footstep_bank", bus: None)` delegates to the existing `FootstepBank`
with the character's `FootstepWalker`, surface probe/terrain lookup, speed and weight.
That row takes ownership of matching automatic bank notifies on the character,
preventing a second legacy play. The bank remains usable without a map.
Decals reference the existing VFX `DecalLibrary` prefabs (including built-ins and
loaded `.decal.ron` assets) and project downward onto physics geometry, excluding the source character and sensors. The probe
starts 10 cm above the action position and covers that lift plus `project_down_m`, so a
contact socket slightly inside the floor lands on its top face. A missed projection, or
one that still starts inside a collider, is unavailable. Camera-shake presets are `bump`, `impact`, `rumble`, `explosion`.
VFX and decals use their existing scene/pool reuse and lifetime handling.

Crowd members use their crowd agent's current tier; `NotifyLod` supplies a tier for
other characters. `lod_max: 1` skips tier 2. Distance uses `NotifyView`, then `AnimLodCamera`, then the nearest synced audio
listener (which follows the active camera by default). A row with no observer is
logged as `distance`. Dispatch and legacy footsteps run after transform propagation
and audio synchronization, so both routes use the same current world pose. Cooldown is per character, map revision and row; a
successful play starts it, failed/missing sinks do not. A registered sound counts as
played only when the mixer starts it: an unknown bus is `unavailable`, and so is a
position no sound path reaches (out of range, or in an airless medium). A map replacement resets it.
The `NotifyRuntime::caps` order is sound, VFX, decal, shake, event; defaults are
64, 64, 64, 32, 256 per presentation frame. Zero disables a kind. Only accepted
actions spend the budget; an `unavailable` cosmetic does not. Actions past a cap
are dropped and counted. Queued gameplay events have a 4096-event backlog limit.
The Event cap also applies at fixed-step delivery across all ticks of a presentation
frame, so frames without ticks cannot create an uncapped burst when ticks resume.

Cosmetics never publish gameplay inputs. `Event` rows preserve the payload and
publish `NotifyGameplayEvent` in the next authoritative `FixedUpdate`, before
fixed animation. Order fixed-step consumers after `FixedUpdateSet::Animation`
to read them in that tick. They cannot use socket, nonzero offset, distance or LOD filters.
Network clients and predicted/proxy entities are denied at collection and delivery.
Queued events are discarded if their source disappears or loses authority before delivery.
Hosts without networking can deny events with `NotifyAuthority(false)`.
Cooldown for Events uses the authoritative fixed clock. No Event system runs in
`PredictedUpdate`; replay cannot consume a gameplay event twice.
Authored montage instant notifies and window openings use their existing
`MontageEvent` records. Window ends and control-flow markers do not trigger
one-shot bindings. These records are consumed privately, preserving the legacy
footstep stream; they do not create another `AnimNotify`. Clip messages (including
clips played by montages) are processed before authored montage records in a frame,
with one shared action budget and cooldown state. Each stream keeps its delivery order.
The original animation crossing collectors handle frame boundaries, wraps, reverse
playback and large steps; the binding layer has no second crossing clock. Existing
collector repeat limits and explicit action budgets still apply.

Each log row contains the notify/payload, frame/entity, map/row, action and `outcome`:
`triggered`, `pending` (awaiting fixed step), `unmatched`, `cooldown`, `lod`, `distance`,
`cap`, `authority`, or `unavailable`. The last includes missing maps, sockets,
presets, action resources, or decal surfaces. `stats` accumulates drops by reason and
successful actions by kind. Counters describe local dispatch, not network replication.
An evicted pending entry cannot change the outcome recorded for a newer notify,
including when names and payloads are identical.

The animation editor's clip notify track includes a collapsible **Notify bindings**
table: load/create a map, edit rows inline, remove/add rows, choose the project
default and undo. Its writes use the same atomic handler as the agent methods.

## Errors and verification

New `data.error_code` values (lowercase): `notify_map_invalid` (bad rows, versions,
parameters or edits), `notify_map_missing` (no loaded map or file), `notify_map_io`
(file read/write), `notify_map_no_undo` (empty undo history). Request-path errors use
the shared `path_outside_project` reason for resolved-path escapes; invalid lexical paths
are `notify_map_invalid`. Normal protocol permission errors apply. `agent.schema`
publishes the per-method error codes and `errors.explain` supplies their recovery hints.
`agent.guide { topic: "notify-bindings" }` serves the bundled task guide.

Run `cargo test -p regia_framework --test notify_bindings --features net` for looping
sounds, bone attachment, crowd-tier culling, large-step order, bank equivalence,
fixed-only gameplay delivery, client denial, filters and caps. Agent tests:
`cargo test -p regia_agent_sim --lib anim_notify_bindings`. Editor path:
`cargo test -p regia_editor --lib notify_bindings_panel`.
Read the log after `play.step` to confirm actions and drops on a running character.

The framework integration target also exercises authoring through the public agent
call path: validation/rejection, dry run, exact undo, reflected component assignment,
and pending/fixed-delivered logs (`notify_map_public_agent_edits_are_atomic_undoable_and_report_fixed_actions`).

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
anim.notify_map_get
```
