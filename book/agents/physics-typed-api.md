# Physics typed API

`regia_physics` exposes a Regia-typed inspection and manipulation surface (`ADR-16908`) with
opaque `BodyHandle`, `ColliderHandle`, and `JointHandle` identifiers and `glam` (`Vec3`, `Quat`)
math. No third-party backend types appear in the public API.

Three read-only agent methods expose these typed snapshots over JSON-RPC: `physics.body_info`,
`physics.collider_info`, and `physics.contact_pairs`. All three require the `read` permission and
never advance or mutate the simulation.

## `physics.body_info`

Returns a read-only typed snapshot of an entity's rigid body from `PhysicsWorld::body_snapshot`,
plus its attached collider handles and combined world-space AABB.

### Parameters

| Name | Type | Required | Meaning |
|---|---|---|---|
| `entity` | integer | yes | Entity id owning a `RigidBody` / `BodyHandle` (from `scene.query_entities`). |

### Result

| Key | Meaning |
|---|---|
| `entity` | Entity id queried. |
| `handle` | `{ raw, generation }` of the entity's `BodyHandle`. |
| `kind` | `"dynamic"`, `"kinematic"`, or `"static"`. |
| `translation` | World-space translation `[x, y, z]` (m). |
| `rotation` | World-space unit quaternion `[x, y, z, w]`. |
| `center_of_mass` | World-space center of mass `[x, y, z]` (m). |
| `linear_velocity` | World-space linear velocity `[x, y, z]` (m/s). |
| `angular_velocity` | World-space angular velocity `[x, y, z]` (rad/s). |
| `mass` | Body mass (kg). |
| `inverse_mass` | Inverse mass (1/kg; `0.0` for static/kinematic bodies). |
| `sleeping` | Whether the body is currently asleep. |
| `can_sleep` | Whether the body is allowed to sleep. |
| `enabled` | Whether simulation of the body is enabled. |
| `ccd` | Whether continuous collision detection is enabled. |
| `gravity_scale` | Gravity multiplier applied to the body. |
| `linear_damping` | Linear velocity damping. |
| `angular_damping` | Angular velocity damping. |
| `dominance_group` | Signed dominance group (`-127..=127`). |
| `colliders` | Array of `{ raw, generation, entity }` for every collider attached to this body. |
| `aabb` | Combined world-space AABB `{ min: [x, y, z], max: [x, y, z] }`, or `null` if no colliders are attached. |

## `physics.collider_info`

Returns a read-only typed snapshot of an entity's collider from `PhysicsWorld::collider_snapshot`.

### Parameters

| Name | Type | Required | Meaning |
|---|---|---|---|
| `entity` | integer | yes | Entity id owning a `Collider` / `ColliderHandle` (from `scene.query_entities`). |

### Result

| Key | Meaning |
|---|---|
| `entity` | Entity id queried. |
| `handle` | `{ raw, generation }` of the entity's `ColliderHandle`. |
| `parent` | `{ raw, generation, entity }` of the owning rigid body, or `null` if detached. |
| `local_translation` | Body-local translation `[x, y, z]` when parented, or `null`. |
| `translation` | World-space translation `[x, y, z]` (m). |
| `rotation` | World-space unit quaternion `[x, y, z, w]`. |
| `aabb` | World-space AABB `{ min: [x, y, z], max: [x, y, z] }`. |
| `sensor` | Whether the collider is a sensor/trigger. |
| `enabled` | Whether the collider is enabled. |
| `friction` | Surface friction coefficient. |
| `restitution` | Surface restitution coefficient. |
| `density` | Material density (kg/m^3). |
| `contact_force_threshold` | Minimum force impulse to emit contact-force events. |
| `collision_groups` | `LayerGroups` `{ memberships, filter }` for collision filtering. |
| `solver_groups` | `LayerGroups` `{ memberships, filter }` for solver contacts. |

## `physics.contact_pairs`

Returns contact pairs currently tracked by `PhysicsWorld::contact_pairs`, sorted deterministically
by `(collider_a, collider_b)` raw handle order.

### Parameters

| Name | Type | Required | Meaning |
|---|---|---|---|
| `active_only` | boolean | no | When `true` (default), returns only pairs with at least one active contact. |
| `limit` | integer | no | Maximum pairs to return (`1..=4096`, default `256`). |

### Result

| Key | Meaning |
|---|---|
| `count` | Number of pairs returned in `pairs`. |
| `total` | Total matching pairs before `limit` truncation. |
| `truncated` | `true` when `total > count`. |
| `pairs` | Array of `{ collider_a, collider_b, entity_a, entity_b, active, normal, point, max_penetration, total_impulse }`. |

## Errors

- `invalid_params`: missing or non-integer `entity`, invalid entity bits, non-boolean `active_only`, or `limit` outside `1..=4096`.
- `not_found`: no `PhysicsWorld` resource in the app, entity has no `BodyHandle` / `ColliderHandle`, or the handle is no longer live in the world.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the tables above say what each param takes.

```json
physics.body_info { "entity": 1 }
physics.collider_info { "entity": 1 }
physics.contact_pairs { "active_only": true, "limit": 64 }
```
