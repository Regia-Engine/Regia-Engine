# Release fragment: scattered trees collide as their capsules (ADR-17161)

## New

- **`regia_terrain::bake_scenery`**: bakes a scatter set's colliders with the `collision_*` proxies of the meshes that have
  them. A tree's trunk and branch capsules come out in the pose the field draws each instance, and the cooked set is
  stored once per mesh. New types: `MeshSeat`, `SceneryBake`, `SceneryProxy`, `SceneryProxyInstance` and
  `SceneryProxyMesh`.
- **`regia_physics::authored_collision::collider_from_set_scaled`**: a collision set's collider at a uniform scale.
- **`terrain.scatter_colliders`**: an `authored` parameter (default true) and an `authored` result object. New error reason
  `scatter_colliders_authored`.
- Guide: how to name and shape collision capsules for plants (`book/agents/collision-proxies.md`).

## Changed

- `terrain.scatter_colliders` lists no sphere for a mesh whose cooked glTF has `collision_*` proxies. Its instances are in
  `authored`.

## Fixed

- None.

## Upgrade

- An agent script that reads the `count`, `digest` or `colliders` of `terrain.scatter_colliders` for a set with such meshes
  gets fewer spheres. Pass `authored: false` for the earlier answer. `bake_scenery_colliders` and
  `bake_scenery_colliders_with_painted` are unchanged.

## Known issues

- Physics takes no scale from an entity's `Transform`: an entity with `AuthoredCollision` and a scale other than 1 collides
  at scale 1. Build the collider with `collider_from_set_scaled` instead.
- A collision node under a non-uniformly scaled parent and turned against it is sheared. Its fitted capsule is
  approximate, and the cook gives no warning.
