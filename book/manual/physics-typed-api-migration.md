# Physics typed API migration

`ADR-16908` removes all third-party physics backend types (`rapier3d`, `rapier2d`, `parry`,
`nalgebra`, `glamx`) from the public API of `regia_physics`, `regia_framework`, and `regia`.
Every public signature now uses `regia_core::math` (`Vec3`, `Quat`) and Regia-owned handle,
descriptor, query, and snapshot types.

See [docs/deprecations.md](../../docs/deprecations.md) for the deprecation schedule and the
complete list of aliases and removed backend-leaking items.

## Handles and aliases

`BodyHandle`, `ColliderHandle`, and `JointHandle` are opaque `(raw: u32, generation: u32)` handles
with `Reflect`, `Serialize`, `Deserialize`, `PartialOrd`, `Ord`, `Hash`, `Default`,
`from_raw_parts`, `into_raw_parts`, `index`, and `generation`.

| Old name | New canonical name | Status |
|---|---|---|
| `RigidBodyHandle` | `BodyHandle` | Deprecated alias (until 2027-03-22) |
| `BodyMarker` | `BodyHandle` | Deprecated alias (until 2027-03-22) |
| `ColliderShape` | `Shape` (alias for `ColliderShape`) | Both supported |
| `RaycastHit` | `RayHit` | Deprecated alias (until 2027-03-22) |
| `ShapeCastHitInfo` | `ShapeHit` | Deprecated alias (until 2027-03-22) |
| `regia_framework::character::RapierCharacterQuery` | `regia_framework::character::PhysicsCharacterQuery` | Deprecated alias (until 2027-03-22) |
| `regia_framework::character::use_rapier_character_controller` | `regia_framework::character::use_physics_character_controller` | Deprecated shim (until 2027-03-22) |

Before:

<!-- ignore-reason: the API before ADR-16908, shown for comparison; it no longer compiles -->
```rust,ignore
use regia_physics::{ColliderHandle, RigidBodyHandle};

fn inspect(query: Query<(&RigidBodyHandle, &ColliderHandle)>, physics: Res<PhysicsWorld>) {
    for (body, collider) in &query {
        let entity = physics.entity_of_body(body.to_handle());
        let col_entity = physics.entity_of_collider(collider.to_handle());
        let _ = (entity, col_entity);
    }
}
```

After:

```rust
# use regia::prelude::*;
use regia_physics::{BodyHandle, ColliderHandle, PhysicsWorld};

fn inspect(query: Query<(&BodyHandle, &ColliderHandle)>, physics: Res<PhysicsWorld>) {
    for (&body, &collider) in &query {
        let entity = physics.entity_of_body(body);
        let col_entity = physics.entity_of_collider(collider);
        let _ = (entity, col_entity);
    }
}
```

## Gravity and layer groups

`Gravity` now stores `regia_core::math::Vec3` directly, and `PhysicsLayers::interaction_groups`
/ `query_groups` return `LayerGroups { memberships: u32, filter: u32 }`.

Before:

<!-- ignore-reason: the API before ADR-16908, shown for comparison; it no longer compiles -->
```rust,ignore
use regia_physics::convert::{from_rapier_vec3, to_rapier_vec3};
use regia_physics::{CollisionLayer, Gravity, PhysicsLayers};

let g = Gravity(to_rapier_vec3(Vec3::new(0.0, -9.81, 0.0)));
let v: Vec3 = from_rapier_vec3(g.0);
let groups = layers.interaction_groups(&CollisionLayer::new(0));
let mask = groups.memberships.bits();
```

After:

```rust,wrap
use regia_core::math::Vec3;
use regia_physics::{CollisionLayer, Gravity, LayerGroups, PhysicsLayers};
# let layers: PhysicsLayers = todo!();

let g = Gravity::new(Vec3::new(0.0, -9.81, 0.0));
let v: Vec3 = g.as_vec3();
let groups: LayerGroups = layers.interaction_groups(&CollisionLayer::new(0));
let mask: u32 = groups.memberships;
```

## Direct `PhysicsWorld` access

Raw backend fields (`bodies`, `colliders`, `impulse_joints`, `multibody_joints`, `islands`,
`broad_phase`, `narrow_phase`, `ccd_solver`, `pipeline`, `soft_bodies`) and `query_pipeline*` are
now crate-private. Use the Regia-typed methods on `PhysicsWorld` and `WorldQueries`.

Before:

<!-- ignore-reason: the API before ADR-16908, shown for comparison; it no longer compiles -->
```rust,ignore
use rapier3d::dynamics::RigidBodyBuilder;
use rapier3d::geometry::ColliderBuilder;
use regia_physics::PhysicsWorld;

let body = physics.bodies.insert(RigidBodyBuilder::dynamic().build());
let col = physics.colliders.insert_with_parent(
    ColliderBuilder::ball(0.5).build(),
    body,
    &mut physics.bodies,
);
let y = physics.bodies.get(body).unwrap().translation().y;
physics.bodies.get_mut(body).unwrap().set_linvel([1.0, 0.0, 0.0].into(), true);
```

After:

```rust,wrap
use regia_core::math::Vec3;
use regia_physics::{BodyDescriptor, ColliderDescriptor, PhysicsWorld};
# let physics: &mut PhysicsWorld = todo!();

let body = physics.spawn_body(&BodyDescriptor::dynamic());
let col = physics
    .spawn_collider(&ColliderDescriptor::ball(0.5), Some(body))
    .expect("valid sphere");
let snap = physics.body_snapshot(body).expect("body exists");
let y = snap.translation.y;
physics.set_body_linear_velocity(body, Vec3::new(1.0, 0.0, 0.0), true);
```

## Shapes, contacts, vehicles, character controller, and destruction

- **Shape validation**: replace `shape_to_shared_shape(&shape).is_some()` with
  `validate_shape(&shape)` or `shape.is_valid()`.
- **Contacts**: replace `physics.narrow_phase.contact_pairs()` / `intersection_pairs()` with
  `physics.contact_pairs()`, `physics.active_contact_pair_count()`, and
  `physics.intersection_pairs()`.
- **Vehicle snapshots**: `VehicleSnapshot.wheels` now holds `Vec<WheelSnapshot>`. Serialized
  `.vehicle-snapshot.ron` v1 and v2 files are byte-identical (`#[serde(transparent)]`). Read wheel
  fields via methods (`wheel.rotation()`, `wheel.steering()`, `wheel.suspension_length()`,
  `wheel.ground_collider()`, etc.).
- **Character controller**: `move_character`, `move_anchored_character`, and
  `capsule_has_headroom` take `Option<BodyHandle>` instead of a backend handle. In
  `regia_framework`, prefer `PhysicsCharacterQuery` and `use_physics_character_controller`.
- **Destruction bridge**: `ActiveSection`, `ActiveChunk`, `DestructionPhysics::{intact_body,
  intact_collider, debris_collider, chunk_of_collider}`, and `destruction::bridge::add_fixed_box`
  all use `BodyHandle` and `ColliderHandle`.
- **Solver hooks**: `PhysicsWorld::set_contact_filter` and `set_pre_solve` pass `BodyHandle`
  pairs to the callbacks instead of backend handles.
