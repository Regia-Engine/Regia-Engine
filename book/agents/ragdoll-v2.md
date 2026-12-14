# Physics v2 ragdolls (agents)

ADR-14307 adds deterministic Soft Step ragdolls (`regia_phys_core::ragdoll`) and a `regia_animation::Skeleton` bridge (`regia_physics::ragdoll_v2`) with Jolt-ported mass/inertia stabilization, `SwingTwist` elliptical cone and twist limits, per-part motor strengths, kinematic velocity drives, and smooth get-up blending. Units: meters, seconds, radians, kilograms. Agent guide topic: `ragdoll-v2`.

## Spawn a ragdoll from a skeleton

```json
{
  "method": "ragdoll.spawn_from_skeleton",
  "params": {
    "bones": [
      { "name": "pelvis", "translation": [0.0, 0.96, 0.0] },
      { "name": "torso", "parent": "pelvis", "translation": [0.0, 0.30, 0.0] },
      { "name": "head", "parent": "torso", "translation": [0.0, 0.28, 0.0] }
    ],
    "position": [0.0, 1.0, 0.0],
    "stabilize": true
  }
}
```

- `bones` (optional): parent-first array of `{ name, parent?, translation?, rotation? }`. Omit to spawn the default 14-part humanoid skeleton.
- `asset_ron` (optional): RON string for an editor-free `RagdollV2Asset` (`format_version: 1`) overriding part shapes, masses, and joint limits. Omit to derive capsules, masses, and limits automatically from the skeleton bind pose.
- `position` (optional): world-space root offset `[x, y, z]` (default `[0.0, 1.0, 0.0]`).
- `stabilize` (optional): run parent-child mass-ratio bounding and inertia conditioning (default `true`).
- Returns `{ id, part_count, parts, mode, stabilized, state_hash }`.

## Set motor strength and drive mode

```json
{
  "method": "ragdoll.set_strength",
  "params": {
    "id": 1,
    "strength": { "torso": 0.8, "head": 1.0 },
    "mode": "powered",
    "steps": 15
  }
}
```

- `id` (required): ragdoll id returned by `ragdoll.spawn_from_skeleton`.
- `strength` (optional): a single number in `0..=1` applied uniformly to every part, or an object `{ "<bone>": 0..=1 }` for per-part motor strength. Strength `0.0` turns motors `Off` and matches a full unpowered ragdoll bit for bit.
- `mode` (optional): `"full"`, `"powered"`, `"kinematic"`, or `"get_up"`. Kinematic and get-up modes temporarily make dynamic parts kinematic and disable their motors. Their targets are refreshed each step; the completed get-up target is held until another mode is selected. Full and powered modes restore the original body motion types and mass data. Static parts stay static.
- `steps` (optional): `0..=600` deterministic fixed steps (`1/60 s`) to advance after applying the change.
- Returns `{ id, mode, strengths: [{ name, strength }], state_hash }`.

## Read part poses

```json
{ "method": "ragdoll.part_poses", "params": { "id": 1 } }
```

Returns `{ id, mode, part_count, state_hash, parts }`, where each part entry has:

- `name`: skeleton bone name.
- `part_index`: index in skeleton order.
- `depth`: joint depth from the root (`0` for root; stored for S8 solver priority mapping).
- `position`: world-space `[x, y, z]` in meters.
- `rotation`: world-space unit quaternion `[x, y, z, w]`.
- `linear_velocity` (m/s), `angular_velocity` (rad/s), `awake` (bool), `strength` (`0..=1`).

## Errors

| Code | Meaning |
|---|---|
| `ragdoll_v2_not_found` | No physics v2 ragdoll exists with the given `id`. |
| `ragdoll_v2_bad_skeleton` | `bones` is empty, has invalid names or transforms, or is not in parent-first topological order. |
| `ragdoll_v2_bad_asset` | `asset_ron` failed to parse, has an unsupported `format_version`, or `stabilize` is not a boolean. |
| `ragdoll_v2_bad_position` | `position` is not a finite 3-number array `[x, y, z]`. |
| `ragdoll_v2_spawn_failed` | Core ragdoll creation failed (unknown/duplicate bone or invalid joint axes). |
| `ragdoll_v2_bad_strength` | `strength` is outside `0..=1` or an empty object. |
| `ragdoll_v2_unknown_bone` | A per-part `strength` entry names a bone that is not part of the ragdoll. |
| `ragdoll_v2_bad_mode` | `mode` is not `"full"`, `"powered"`, `"kinematic"`, or `"get_up"`. |
| `ragdoll_v2_bad_steps` | `steps` is not an integer in `0..=600`. |

`F0003` reports a required `id` parameter missing at dispatch. A failed spawn leaves no parts or consumed ragdoll id.

## Verify

1. Call `ragdoll.spawn_from_skeleton {}` and record `id`.
2. Call `ragdoll.set_strength { "id": 1, "strength": 1.0, "mode": "powered", "steps": 30 }` and inspect `ragdoll.part_poses { "id": 1 }` to confirm parts hold near their animated pose.
3. Call `ragdoll.set_strength { "id": 1, "strength": 0.0, "mode": "full", "steps": 60 }` and confirm `ragdoll.part_poses` shows the ragdoll falling under gravity and settling deterministically (`state_hash` reproducible across runs).

An `asset_ron` document must request the shared World's positive substep count (eight by default).
A mismatch returns `ragdoll_v2_spawn_failed` without creating a ragdoll. Facade callers can configure
`WorldDef::substeps` before spawning to use another count for that World.

## Solver resolution and priorities

`ragdoll.set_strength` also accepts optional `solver: { substep_multiplier: 1|2|4, priorities: bool }`.
Both it and `ragdoll.part_poses` return `solver: { substep_multiplier, effective_multiplier,
joint_priorities, overflow_constraints }`. Invalid solver input returns `ragdoll_v2_bad_solver`
before changing strength. See [Physics solver priorities and island substeps](physics-solver-scheduling.md)
for the shared-island behavior, color budget, host API, and verification commands.
