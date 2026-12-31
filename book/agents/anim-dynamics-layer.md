# Animation dynamics layer (agents)

Secondary-motion rigid-body dynamics inside an animation layer stack (`ADR-14316`, `docs/specs/17-animation.md` § 5.12). Authors tails, antennas, ropes, chains, hinged flaps, doors, and falling props on `regia_phys_core`, previews editable viewport gizmos, and bakes or flattens results to ordinary clip keys.

## Architecture and determinism

- **One solver.** Every enabled dynamics layer owns its own independent `regia_phys_core::World` instance. Multiple dynamics layers in one stack do not collide or interact. No second solver implementation or position-based chain solver is used.
- **Zero cost when disabled.** A disabled dynamics layer owns no `World` (`has_world: false`) and performs zero evaluation work.
- **Layer stack ordering.** Layers below a dynamics layer evaluate first and feed its kinematic controllers, anchored pivots, and articulation FK targets. Layers above polish its output (e.g., an additive keyframe layer on top of a simulated tail).
- **Runtime pose order.** In `PostUpdateSet::AnimationApply`, `DynamicsLayers` runs immediately after `PhysicsPoseBlend` (the ragdoll blend) and before foot placement, gait rig, eye gaze, rig drivers, and `SpringBones` (which remain intact).
- **Fixed-step Strict baking.** Bakes always step in `Mode::Strict` with `PinnedLibm` at the layer's configured `step_hz` (default `60.0` Hz, `4` substeps), never variable frame time. Wind turbulence uses `regia_core::math::Rng` and `regia_phys_core::field::gradient_noise_1d` with no system randomness or wall-clock time. Identical inputs produce byte-identical canonical key tracks across `x86_64` and `aarch64`.

## Body kinds, joints, shapes, and wind

- **Body kinds:** `dynamic` (free rigid body), `kinematic` (follows its controller via `World::set_target_transform`, pushes dynamic bodies), `anchored` (dynamic body attached to a kinematic controller anchor via a `SixDofJoint`; all six axes start `locked`), and `articulation` (ordered FK chain of dynamic links joined by `SwingTwistJoint` drives with auto-guessed capsule shapes and principal-moment inertia conditioning).
- **Shapes:** `sphere` (`radius`), `box` (`half_width`, `half_height`, `half_depth`), `capsule` (`radius`, `half_height`), each with an editable local offset and viewport gizmo.
- **Joint axes and drives:** per-axis `locked`, `limited { low, high }`, or `free` across `translate_x`, `translate_y`, `translate_z`, `twist`, `swing1`, `swing2`; linear and angular drives with `stiffness`, `damping`, and `max_force`. A joint with `actor0` omitted acts as a world-space attractor at `local_pose0`.
- **Wind field:** blows along the wind gizmo's local `+Z` axis with seeded gradient-noise turbulence (`strength`, `turbulence_strength`, `turbulence_frequency`, `turbulence_speed`, `seed`).

## Runtime methods

### `anim.dynamics_list`

Inspect the `DynamicsLayers` component attached to a rig entity.

Params: `entity` (rig entity id).
Returns `{ entity, count, layers: [{ index, name, kind, enabled, weight, blend_mode, has_world, step_count, world_bodies, world_joints, settings, bodies, articulations, winds, joints }] }`.

```json
{"method": "anim.dynamics_list", "params": {"entity": 4294967301}}
```

### `anim.dynamics_set_enabled`

Enable or disable a dynamics layer on `entity`. Disabling drops the layer's `World` immediately.

Params: `entity`, `layer` (name or zero-based index), `enabled` (bool).
Returns `{ entity, layer }`.

```json
{"method": "anim.dynamics_set_enabled", "params": {"entity": 4294967301, "layer": "secondary", "enabled": false}}
```

### `anim.dynamics_bake`

Deterministically bake a rig entity's dynamics layers over `[from, to]` in `Mode::Strict`.

Params: `entity`, `from?` (default `0`), `to?` (default clip end), `fps?` (default clip sample rate or `60`), `clip?`, `mode?` (`"all_frames"` default, `"on_twos"`, `"in_keys"`, `"union_keys"`), `interval?`, `offset?`.
Returns `{ entity, clip, from, to, fps, key_frame_count, simulated_steps, track_count, canonical_key_bytes, canonical_key_hash }`.

```json
{"method": "anim.dynamics_bake", "params": {"entity": 4294967301, "from": 0, "to": 60, "mode": "all_frames"}}
```

## Editor methods

All editor methods operate on the Animation editor's preview rig (demo biped if none loaded). All authoring edits record one undo entry. Bake and flatten restore both the layer stack and the clip together on `editor.undo`; `editor.redo` reapplies both. Rejected edits leave the stack and clip unchanged. Layer stacks are session state and are not saved in `.animedit.ron`.

### `editor.anim_dynamics_list`

Returns `{ rig, layers }` for the active preview rig's animation layer stack.

### `editor.anim_dynamics_add_layer`

Params: `name?`, `kind?` (`"dynamics"` default or `"keyframe"`), `blend_mode?` (`"blend"`, `"additive"`, `"subtractive"`), `weight?` (`0..=1`), `clip?`.
Returns `{ index, name, kind, layer_count }`.

### `editor.anim_dynamics_remove_layer`

Params: `layer` (name or index).
Returns `{ removed, layer_count }`.

### `editor.anim_dynamics_set_layer`

Params: `layer`, `enabled?`, `weight?`, `blend_mode?`, `gravity_enabled?`, `gravity?` (`[x, y, z]`), `substeps?` (`1..=32`), `scale?` (`> 0`), `step_hz?` (`(0, 480]`), `show_gizmos?`, `seed?`.
Returns `{ layer }`.

### `editor.anim_dynamics_add_body`

Params: `layer`, `name`, `joint`, `kind?` (`"dynamic"` default, `"kinematic"`, `"anchored"`), `shape?`, `props?`, `anchor_joint?`.
Returns `{ layer, body_index, name, kind }`.

### `editor.anim_dynamics_add_articulation`

Params: `layer`, `name`, `joints` (ordered FK joint names; starting on an existing articulation's last joint extends it), `stiffness?`, `damping?`, `max_force?`, `pin_root?`.
Returns `{ layer, articulation_index, name, link_count, extended, links }`.

### `editor.anim_dynamics_add_wind`

Params: `layer`, `name?`, `strength?`, `turbulence_strength?`, `turbulence_frequency?`, `turbulence_speed?`, `position?`, `rotation?`, `seed?`.
Returns `{ layer, wind_index, name }`.

### `editor.anim_dynamics_add_joint`

Params: `layer`, `name`, `actor0?` (omit for world-space attractor), `actor1`, `local_pose0?`, `local_pose1?`, `limits?`.
Returns `{ layer, joint_index, name, is_attractor }`.

### `editor.anim_dynamics_edit_shape`

Params: `layer`, `body?` or (`articulation` + `link_index`), `shape`, `offset?`.
Returns `{ layer, shape, offset }`.

### `editor.anim_dynamics_gizmos`

Params: `layer`, `clip?`, `time?`.
Returns `{ layer, visible, count, gizmos }`.

### `editor.anim_dynamics_bake`

Params: `layer`, `clip?`, `from?`, `to?`, `fps?`, `mode?`, `interval?`, `offset?`.
Bakes the dynamics layer to ordinary keys in place and updates the preview rig clip (undoable).
Returns `{ layer, clip, key_frame_count, simulated_steps, canonical_key_bytes, canonical_key_hash }`.

### `editor.anim_dynamics_flatten`

Params: `layer` (index `>= 1` or name), `clip?`, `from?`, `to?`, `fps?`, `mode?` (`"union_keys"` default), `interval?`, `offset?`.
Flattens `layer` into the layer directly below it and updates the preview rig clip (undoable).
Returns `{ remaining_layers, clip, key_frame_count, simulated_steps, canonical_key_bytes, canonical_key_hash }`.

```json
{"method": "editor.anim_dynamics_add_layer", "params": {"name": "TailDyn", "kind": "dynamics"}}
{"method": "editor.anim_dynamics_add_articulation", "params": {"layer": "TailDyn", "name": "tail", "joints": ["spine", "chest", "neck", "head"]}}
{"method": "editor.anim_dynamics_bake", "params": {"layer": "TailDyn", "from": 0, "to": 60, "mode": "all_frames"}}
```

## Error codes (`data.reason`)

| Code | Meaning |
|---|---|
| `no_rig` | Preview rig could not be resolved |
| `no_skeleton` | Entity has no `SkinnedMesh` skeleton |
| `no_dynamics` | Entity has no `DynamicsLayers` component |
| `unknown_layer` | Layer name or index does not exist |
| `unknown_body` | Body or skeleton joint name does not exist |
| `unknown_joint` | Joint name does not exist |
| `unknown_wind` | Wind field name does not exist |
| `unknown_articulation` | Articulation name or link index does not exist |
| `unknown_clip` | Named clip is absent from the animator or preview rig |
| `clip_required` | Graph animator has multiple clips and `clip` was omitted |
| `bad_setting` | Invalid numeric, enum, or shape setting |
| `bad_chain` | Empty, duplicate, or non-descending FK chain |
| `bad_range` | Invalid frame range (`from > to` or exceeds limit) |
| `not_dynamics_layer` | Target layer is a keyframe layer, not a dynamics layer |
| `cannot_flatten` | Layer has no destination layer below it |

## Verification

- `cargo test -p regia_animation --test dynamics_layer_acceptance` (disabled zero-world check, kinematic push & velocity caps, anchored locked-by-default & hinged drive, FK articulation shape guess / extend / first-joint limits, directional wind turbulence, body-to-body & attractor joints, stack polish & flatten modes, Strict canonical key-byte golden, runtime ECS order alongside spring bones).
- `cargo test -p regia_animation --release --test dynamics_layer_acceptance bench_32_link_chain_60hz_4_substeps -- --ignored --nocapture` (32-link chain cost measurement, recorded in `docs/perf-log.md`).
- `cargo test -p regia_agent_sim --lib anim_dynamics` (`anim.dynamics_list`, `anim.dynamics_set_enabled`, `anim.dynamics_bake`).
- `cargo test -p regia_editor --lib anim::dynamics_panel` (full editor authoring, gizmo visibility, flatten, and undo round-trip).

## Editor request examples

Each line is a separate request after loading a rig and choosing a clip. Replace `joint_name` with a joint from that rig.

```json
{"method":"editor.anim_dynamics_list","params":{}}
{"method":"editor.anim_dynamics_add_layer","params":{"name":"Secondary"}}
{"method":"editor.anim_dynamics_set_layer","params":{"layer":"Secondary","enabled":true,"weight":0.5}}
{"method":"editor.anim_dynamics_add_body","params":{"layer":"Secondary","name":"tip","joint":"joint_name","kind":"dynamic"}}
{"method":"editor.anim_dynamics_add_articulation","params":{"layer":"Secondary","name":"chain","joints":["joint_name"]}}
{"method":"editor.anim_dynamics_add_wind","params":{"layer":"Secondary","name":"wind","strength":2.0}}
{"method":"editor.anim_dynamics_add_joint","params":{"layer":"Secondary","name":"pull","actor1":"tip","local_pose0":[0.0,1.0,0.0]}}
{"method":"editor.anim_dynamics_edit_shape","params":{"layer":"Secondary","body":"tip","shape":{"kind":"sphere","radius":0.1},"offset":[0.0,0.1,0.0]}}
{"method":"editor.anim_dynamics_gizmos","params":{"layer":"Secondary","time":0.0}}
{"method":"editor.anim_dynamics_bake","params":{"layer":"Secondary","from":0,"to":30}}
{"method":"editor.anim_dynamics_flatten","params":{"layer":"Secondary","from":0,"to":30}}
{"method":"editor.anim_dynamics_remove_layer","params":{"layer":1}}
```

Bake replaces the dynamics layer with a full-weight Blend keyframe layer because the recorded pose already includes its original weight and blend mode. Fixed simulation steps run in chronological order; simultaneous steps run from lower to upper layers. Changing the recording interval does not change simulation at retained key times.

The viewport picks the closest drawn wireframe within six pixels, with stable layer/object order breaking ties. Hidden and disabled gizmos cannot be selected. Capsule wireframes include the hemispherical caps; joint markers use the authored local pivots. Gizmo selection is view state.

Runtime `anim.dynamics_set_enabled` requires Play permission because it changes playback state. Runtime list and bake require Read permission; bake returns metrics without changing the rig or its clips. Editor authoring requires EditScene permission.

Bake requests refuse durations above 1000000 seconds, non-finite times, and more than 1000000 total physics steps across enabled layers with `bad_range`. This bound applies even when sparse recording writes only a few keys. Omitting `to` at the largest frame index saturates the default end at that index.

## Result details

`settings` contains `gravity_enabled`, `gravity`, `substeps`, `scale`, `step_hz`, `show_gizmos`, and `seed`. A runtime keyframe row instead has `clip` and `tracks` in addition to the common `index`, `name`, `kind`, `enabled`, `weight`, and `blend_mode` keys.

Editor dynamics rows have those common keys plus `has_world`, `settings`, `bodies: [{name,joint,kind,shape}]`, `articulations: [{name,links:[{joint,shape}]}]`, `winds: [{name,enabled,strength,turbulence_strength}]`, and `joints: [{name,is_attractor}]`. Editor keyframe rows have `clip` and the common keys.

Shapes in results use Rust enum serialization: `{"Sphere":{"radius":0.1}}`, `{"Box":{"half_width":0.1,"half_height":0.2,"half_depth":0.3}}`, or `{"Capsule":{"radius":0.1,"half_height":0.2}}`. Request shapes use the `kind` form shown above. `offset` is `[x,y,z]` in joint-local meters. Articulation `links` returned by add/extend contain `{joint,shape,offset}` objects.

Gizmo results are tagged enum objects. `Shape` contains `id`, `label`, `joint`, `kind`, `shape`, `position`, and `rotation`; `Wind` contains `id`, `label`, `origin`, `direction`, `strength`, and `turbulence_strength`; `Joint` contains `id`, `label`, `position_a`, `position_b`, and `is_attractor`. Positions are in rig space and rotations use `[x,y,z,w]`.

Articulation swing ranges use symmetric half-cone limits: `low` must equal `-high`. Asymmetric articulation swing ranges return `bad_setting` rather than widening the authored interval. Standalone anchored bodies and explicit six-DOF joints support asymmetric swing limits in Pyramid mode; Cone mode requires symmetric swing ranges; articulation twist ranges also remain asymmetric.

Joint-limit request objects also accept `swing_type` (`"cone"` or `"pyramid"`), `drive_target_position` (`[x,y,z]`), and `drive_target_rotation` (`[x,y,z,w]`). For example:

```json
{"method":"editor.anim_dynamics_add_body","params":{"layer":"Secondary","name":"flap","joint":"joint_name","kind":"anchored","anchor_joint":{"swing_type":"pyramid","swing1":{"low":0.1,"high":0.5},"drive_target_position":[0.0,0.0,0.0],"drive_target_rotation":[0.0,0.0,0.0,1.0]}}}
```

Bake-in-place stores keys only for the dynamics layer's affected joints. Flatten-down stores the union of the two enabled layers' affected joints. Other lower-layer tracks stay live and editable. Both operations return the full evaluated prefix clip for preview playback and composite metrics; that returned clip can contain more tracks than the stored replacement layer.

Body, articulation, wind, and joint names must each be unique within their own layer namespace. Duplicate names return `bad_setting`; rejected editor requests preserve authored state and undo history. A body and an articulation may share a name because their references use different namespaces.
