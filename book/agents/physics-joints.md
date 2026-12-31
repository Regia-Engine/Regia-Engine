# Mechanical physics joints (agents)

Regia Physics provides four mechanical constraint joints in `regia_phys_core` and `regia_physics` (`JointKind`, ADR-16716):

- **Gear** (`JointKind::Gear`): couples rotation of body A about `axis_a` with rotation of body B about `axis_b` under `w_a · axis_a + ratio * (w_b · axis_b) = 0`. Positive `ratio` drives meshing external gears in opposite directions (`ratio = teeth_b / teeth_a`); negative `ratio` drives both in the same direction.
- **Rack-and-pinion** (`JointKind::RackAndPinion`): couples rotation of body A (pinion) about `hinge_axis` with linear translation of body B (rack) along `slider_axis` under `w_a · hinge_axis - ratio * (v_b · slider_axis) = 0`, where `ratio` is in radians per meter (`2 * pi * rack_teeth / (rack_length * pinion_teeth)`).
- **Pulley** (`JointKind::Pulley`): links body A's anchor and body B's anchor over two fixed world-space pulley points (`fixed_point_a`, `fixed_point_b`) keeping `len_a + ratio * len_b` within `[min_length, max_length]`. Negative bounds auto-measure the initial effective length on the first step.
- **Hermite path** (`JointKind::Path`): constrains body B to follow a piecewise cubic Hermite spline in body A's local frame (`points`, `looped`), with six orientation modes (`free`, `around_tangent`, `around_normal`, `around_binormal`, `to_path`, `fully_constrained`), endpoint limits on open paths, passive friction, and velocity or position motors along the path tangent.

These four joints run on the default `phys_v2` Soft Step solver and are deterministic (identical state hash across repeated runs and across `DetState` snapshots).

## Methods

### `physics.joints`

Read-only (`Permission::Read`). Lists every entity holding a `Joint` component in ascending entity-id order, or inspects one entity when `entity` is provided.

Parameters:

| Field | Type | Required | Description |
|---|---|---|---|
| `entity` | integer | no | Entity id (`u64`) to inspect. |

```text
physics.joints { "entity": 4294967296 }
```

Result: `{ count, joints: [{ entity, connected, kind, anchor, connected_anchor, break_force, no_contacts, live, params, path_fraction?, effective_length? }] }`.

### `physics.joint_create`

Mutating (`Permission::EditScene`). Creates or replaces a `Joint` component on `entity` linked to `connected`.

Parameters:

| Field | Type | Required | Description |
|---|---|---|---|
| `entity` | integer | yes | Owner entity id (`u64`). |
| `connected` | integer | yes | Connected entity id (`u64`), distinct from `entity`. |
| `kind` | string | yes | `gear`, `rack_and_pinion`, `pulley`, `path`, `fixed`, `revolute`, `prismatic`, `spherical`, or `distance`. |
| `anchor` | `[f32; 3]` | no | Local anchor on `entity` (default `[0, 0, 0]`). |
| `connected_anchor` | `[f32; 3]` | no | Local anchor on `connected` (default `[0, 0, 0]`). |
| `break_force` | number | no | Linear break force in N (`0` = unbreakable). |
| `no_contacts` | boolean | no | Disable contacts between the two bodies (`JointNoContacts`). |
| `params` | object | no | Kind-specific fields (`axis_a`, `axis_b`, `ratio`, `teeth_a`, `teeth_b`, `hinge_axis`, `slider_axis`, `rack_teeth`, `pinion_teeth`, `rack_length`, `fixed_point_a`, `fixed_point_b`, `min_length`, `max_length`, `points`, `looped`, `rotation_mode`, `motor_mode`, `motor_target`, `motor_stiffness`, `motor_damping`, `max_force`, `max_friction`). |

For `kind: "path"`, `params.points` accepts either an array of `[x, y, z]` positions (converted to smooth Catmull-Rom tangents) or an array of `{ position, tangent?, normal? }` objects (at least 2 points).

```text
physics.joint_create { "entity": 4294967296, "connected": 4294967297, "kind": "gear", "params": { "axis_a": [0, 0, 1], "axis_b": [0, 0, 1], "teeth_a": 10, "teeth_b": 30 } }
physics.joint_create { "entity": 4294967296, "connected": 4294967297, "kind": "path", "params": { "points": [[0, 0, 0], [2, 0, 0], [4, 2, 0]], "rotation_mode": "to_path", "motor_mode": "velocity", "motor_target": 2.0 } }
```

### `physics.joint_path_sample`

Read-only (`Permission::Read`). Evaluates a `JointKind::Path` spline in world space at `fraction`, or projects a world-space `point` onto the closest point on the curve.

Parameters:

| Field | Type | Required | Description |
|---|---|---|---|
| `entity` | integer | yes | Entity carrying a `JointKind::Path`. |
| `fraction` | number | no | Path fraction to evaluate (defaults to live `path_fraction`, or `0.0`). |
| `point` | `[f32; 3]` | no | World-space point to project onto the closest spline point. |

```text
physics.joint_path_sample { "entity": 4294967296, "point": [2.0, 3.0, 0.0] }
```

Result: `{ entity, fraction, position, tangent, normal, binormal, speed?, distance?, approx_length, looped }`.

### `physics.joint_set_motor`

Mutating (`Permission::Play`). Updates motor controls on a `Path`, `Revolute` or `Prismatic` joint.

Parameters:

| Field | Type | Required | Description |
|---|---|---|---|
| `entity` | integer | yes | Entity carrying a motorized `Joint`. |
| `motor_mode` | string | no | `off`, `velocity` or `position`. |
| `motor_target` | number | no | Target velocity (m/s or rad/s) or target fraction/position. |
| `motor_stiffness` | number | no | Position motor spring frequency (Hz) or stiffness (`>= 0`). |
| `motor_damping` | number | no | Motor damping ratio or damping (`>= 0`). |
| `max_force` | number | no | Maximum motor force in N (`0` = unlimited). |
| `max_friction` | number | no | Passive friction force in N when motor is `off` (`>= 0`). |

```text
physics.joint_set_motor { "entity": 4294967296, "motor_mode": "position", "motor_target": 1.5, "max_force": 80.0 }
```

## Editor visualization and inspector

- Selecting any joint entity (or enabling Show Colliders) renders viewport gizmos via `regia_editor::joint_gizmo`: meshing gear circles with axis indicators, pinion circles with rack rails, pulley ropes and fixed sheaves, and sampled Hermite path curves with control-point markers and follower tethers.
- The Inspector shows reflected `Joint` fields plus a mechanical summary section (`regia_editor::joint_inspector`) with ratio/travel readouts, current pulley rope length, live path fraction, and waypoint/tangent helpers.

## Error codes

| Code | RPC code | Meaning |
|---|---|---|
| `joint_invalid_params` | `F0002` | Missing, non-finite, out-of-range parameter, or unknown joint kind/mode. |
| `joint_missing_entity` | `F0003` | Entity does not exist or does not hold a `Joint` component. |
| `joint_same_body` | `F0002` | `entity` and `connected` refer to the same entity. |
| `joint_not_path` | `F0002` | `physics.joint_path_sample` called on a non-path joint. |
| `joint_no_motor` | `F0002` | `physics.joint_set_motor` called on a joint kind without a motor. |
