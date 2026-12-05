# Mesh colliders (agents)

A static or kinematic body can collide with the triangles it draws: give the entity
`regia_physics::MeshCollider { mesh }` and, the first frame the `AssetServer` can read the cooked
mesh, it gets a `Collider` whose shape is `ColliderShape::TriMesh` and a `MeshColliderStatus`
(spec 15 § 2, ADR-10569). Use it for level geometry and large props whose collision is their
surface; for a simpler shape author `collision_*` proxies instead (`agents/collision-proxies.md`).

```rust,wrap
# use regia::prelude::*;
# let mut commands: Commands = todo!();
use regia_physics::{MeshCollider, RigidBody};

commands.spawn((
    RigidBody::static_body(),
    MeshCollider::new("assets/level/courtyard.glb"),
));
// A frame later: Collider { shape: TriMesh { .. } } and
// MeshColliderStatus::Attached { parts, vertices, triangles, as_hull: false }.
```

- `mesh` is a project-relative path or an asset id as text. A glTF collides with every part of
  its cooked model (node transforms baked, LOD 0); the id of one cooked mesh sub-asset collides with
  that mesh alone.
- Triangles with an index outside the mesh, two equal indices or a non-finite vertex are dropped.
- A dynamic body cannot use a triangle mesh: it collides as the convex hull of the vertices
  (`as_hull: true`, a warning). A mesh too flat for a hull stays triangles, and the fixed step skips
  it for a dynamic body.
- An explicit `Collider` on the entity wins; the component is then ignored.
- The attach runs in `PreUpdate` in the order the components arrived, so runs are deterministic.

From an agent: `MeshCollider` is a reflected component, so add it with the scene methods that add
components (`scene.add_component`, or in a spawned prefab or level), then read
`MeshColliderStatus` from the entity inspection. From code, `load_mesh_collider(&mut server, mesh)`
returns the merged triangles and `collider_from_triangles` the collider.

## Error codes

`MeshColliderStatus::Failed { code, message }`:

| Code | Meaning |
|---|---|
| `unknown_mesh` | No manifest entry for the path, or neither a cooked model nor a mesh under the id. |
| `mesh_unreadable` | A cooked file is there but could not be read. |
| `mesh_corrupt` | A cooked mesh did not decode or unpack. |
| `model_corrupt` | The glTF's cooked part list did not decode. |
| `mesh_no_triangles` | No usable triangle is left. |
