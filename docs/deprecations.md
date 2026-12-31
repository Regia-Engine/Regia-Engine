# Deprecations

Regia Engine ships on a rolling release cadence. Public API deprecations follow a time-based
policy alongside the `cargo xtask api-snapshot` retirement gate (`ADR-2527`, `docs/specs/57` § 11.1):

- **Notice window**: every deprecated item carries `#[deprecated(since = "...", note = "...")]`
  naming its replacement and tracking ADR, is listed in this registry, and is recorded in the
  crate API snapshot (`<path> deprecated`) for at least **30 days** before removal.
- **Retention window**: deprecated compatibility aliases and shims remain available for at least
  **90 days** from their deprecation date (and at least one release boundary) before retirement.
- **Retirement**: an item is removed only after its earliest removal date has passed and its
  `deprecated` marker has already shipped in `docs/api-snapshots/`.

## Active deprecations

| Crate | Deprecated item | Kind | Replacement | Deprecated | Earliest removal | ADR |
|---|---|---|---|---|---|---|
| `regia_physics` | `RigidBodyHandle` | type alias | `BodyHandle` | 2026-12-22 | 2027-03-22 | ADR-16908 |
| `regia_physics` | `BodyMarker` | type alias | `BodyHandle` | 2026-12-22 | 2027-03-22 | ADR-16908 |
| `regia_physics` | `RaycastHit` | type alias | `RayHit` | 2026-12-22 | 2027-03-22 | ADR-16908 |
| `regia_physics` | `ShapeCastHitInfo` | type alias | `ShapeHit` | 2026-12-22 | 2027-03-22 | ADR-16908 |
| `regia_physics` | `PhysicsWorld::step_rapier_simulation` | method | `PhysicsWorld::step_simulation` | 2026-12-22 | 2027-03-22 | ADR-16908 |
| `regia_framework` | `character::RapierCharacterQuery` | type alias | `character::PhysicsCharacterQuery` | 2026-12-22 | 2027-03-22 | ADR-16908 |
| `regia_framework` | `character::use_rapier_character_controller` | function | `character::use_physics_character_controller` | 2026-12-22 | 2027-03-22 | ADR-16908 |

## Removed items with no alias (leaked backend types, ADR-16908)

Items whose signatures or fields directly exposed third-party physics backend types (`rapier3d`,
`parry`, `glamx`) cannot carry a backend-free compatibility alias and were removed or made
crate-private in `ADR-16908`. See [Physics typed API migration](../book/manual/physics-typed-api-migration.md).

| Crate | Removed public item | Replacement |
|---|---|---|
| `regia_physics` | `pub mod convert` (`to_rapier_*`, `from_rapier_*`) | Use `regia_core::math::{Vec3, Quat}` directly |
| `regia_physics` | `pub mod tracked_sets` and root re-exports (`TrackedBodySet`, `TrackedColliderSet`, `TrackedIslandManager`, `TrackedBroadPhase`) | `PhysicsWorld` typed facade methods (`body_count`, `body_snapshot`, `spawn_body`, `set_body_*`, etc.) |
| `regia_physics` | `PhysicsWorld.{bodies, colliders, impulse_joints, multibody_joints, soft_bodies, islands, broad_phase, narrow_phase, ccd_solver, pipeline}` | `PhysicsWorld` typed inspection, creation, mutation, contact, and stepping methods |
| `regia_physics` | `PhysicsWorld::{query_pipeline, query_pipeline_mut}` | `WorldQueries` / `PhysicsQuery` |
| `regia_physics` | `shape_to_shared_shape` | `validate_shape(&Shape)` / `Shape::is_valid(&self)` |
| `regia_physics` | `BodyHandle::{from_rapier, to_handle}`, `ColliderHandle::{from_rapier, to_handle}`, `JointHandle::{from_rapier, to_handle}` | `from_raw_parts` / `into_raw_parts` / `index` / `generation` |
| `regia_physics` | `LockedAxes::to_rapier`, `CombineRule::to_rapier` | Pass `LockedAxes` / `CombineRule` to `RigidBody`, `Collider`, `BodyDescriptor`, `ColliderDescriptor`, or `PhysicsWorld::set_body_locked_axes` |
| `regia_physics` | `Gravity(pub rapier3d::math::Vector)` | `Gravity(pub Vec3)` |
| `regia_physics` | `PhysicsLayers::{interaction_groups, query_groups}` returning `rapier3d::geometry::InteractionGroups` | Returns Regia-owned `LayerGroups { memberships: u32, filter: u32 }` |
| `regia_physics` | `VehicleSnapshot.wheels: Vec<rapier3d::control::Wheel>` | `VehicleSnapshot.wheels: Vec<WheelSnapshot>` (`#[serde(transparent)]`, byte-identical `.vehicle-snapshot.ron`) |
| `regia_physics` | Rapier-typed signatures on `move_character`, `move_anchored_character`, `capsule_has_headroom`, `WheelState.ground_collider`, `PhysicsWorld::{entity_of_body, entity_of_collider, remove_body, remove_collider, set_contact_filter, set_pre_solve}`, and `destruction::bridge` (`ActiveSection`, `ActiveChunk`, `DestructionPhysics`, `add_fixed_box`) | Regia `BodyHandle` and `ColliderHandle` |
