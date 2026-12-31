# Scatter gameplay colliders

Seeded scatter ([terrain scatter](terrain-scatter.md)) is drawn by the `ScatterField`. Its
rocks are visual. A game whose simulation must stop a walking body at the large rocks, on
every peer, needs the same rocks as data. `regia_terrain` gives it three pieces (ADR-8029):

- a **world-anchored placement grid**: rocks inside a map do not move when the map grows by a
  backdrop ring, or when a low tier drops the ring;
- a **collider bake**, `bake_scenery_colliders`: the same deterministic placement on the CPU (no
  GPU, no cook), one sphere per instance that stands taller than a threshold;
- a **push-out query**, `SphereBlockers`: moves a vertical body out of the spheres that block it.

The agent method `terrain.scatter_colliders` runs the bake over the world's terrain.

## Map-edge and world-anchored grids

Each scatter class places its instances cell by cell. A cell's instances are a pure function
of the set seed, the class name and the cell's index. So the anchor of the cell grid decides
where every rock goes.

- **Map edge** (`PlacementOrigin::MapEdge`, the default). Cell `(0, 0)` starts at the map's
  −X/−Z corner. This is how every earlier release placed, bit for bit. If you grow the map, every
  cell is renumbered and every rock moves.
- **World** (`PlacementOrigin::World(WorldAnchor)`). Cells are counted from a fixed world point,
  `origin`, in both directions. Cells may have negative indices. Growing or shrinking the map
  around the anchor leaves the cells that both maps cover unchanged.

Under a world anchor, heights and normals are read relative to the anchor's sample, never
through the map's extent. Two maps give the same bits for a rock when all of these hold:

- they hold the same samples at the same world points;
- they have the same sample spacing;
- the anchor sits on a sample of each. `WorldAnchor::lattice_aligned(map)` returns that sample,
  or `None`. An unaligned anchor still places deterministically, but reads the map by its
  extent, so the bits may differ between map sizes.

Three inputs still follow the map placed on:

- **Density maps.** A class density map is stretched over the map it is given with.
- **Layer altitude range.** A layer band that reaches the map's lowest or highest ground keeps
  full weight there. A backdrop of another altitude moves that range. Pin it with
  `WorldAnchor::pinned_to(origin, &inner_map)` or `altitude_range: Some([lo, hi])`.
- **The edge strip.** Within one sample of a map's edge, the normal is one-sided. A rock there
  may differ from the same spot on a larger map.

A host opts in on both sides:

<!-- ignore-reason: a host fragment; the set, maps, mesh library and extent lookup come from the host's own loading code -->
```rust,ignore
let origin = PlacementOrigin::World(WorldAnchor::pinned_to([0.0, 0.0], &inner_map));
let field = ScatterField::new(&set, source, &library, key_base)?.with_placement_origin(origin);
let colliders = bake_scenery_colliders(&set, inner_inputs, &origin, extent_of, &settings)?;
```

`ScatterField::set_placement_origin` drops every resident tile. The next update places them
again. Switching an existing map to a world anchor moves its rocks once, so re-bake its
colliders when you switch.

Give the same origin to every other reader of the placement (ADR-8496), or it answers with the
map-edge rocks:

- **Forest queries** (`ScatterQuery`, which the forest flight, the corridor tool and the
  `forest.*` agent methods read): `ScatterQuery::with_placement_origin(origin)`. Its cell
  indices (`ScatterHit::cell`, `cell_range`, `cell_hits`) then count from the anchor and may be
  negative.
- **The HLOD scatter proxies** of the stream cook: set `StreamScatter::placement_origin` (the
  map's local frame, as the field).

Or store the origin in the set (`.scatter.ron` v3, ADR-10530):
`placement_origin: World(origin: (0.0, 0.0), altitude_range: Some((lo, hi)))`. The field
(`ScatterField::new`), the forest query (`ScatterQuery::new`), the HLOD cook
(`StreamScatter::from_cooked`, so `regia cook` too) and this method then start from it with no
host call. A v2 file, or a set without the field, is `MapEdge`.

`bake_scenery_colliders` places only the seeded instances. `bake_scenery_colliders_with_painted(set, inputs,
origin, &painted, extent_of, &settings)` also takes the instances a designer painted by hand (the
`PaintedScatter` that `ScatterField::set_painted` draws; KI-WD-040, ADR-10235): each stands where the field draws it
(its stored position, not re-seated onto ground edited since), under the same threshold, clip and mirror, found by
class name and mesh path (an instance of a class or mesh the set no longer has is dropped). With an empty store the
result is `bake_scenery_colliders`'s, bit for bit.

Placement covers the map's true rectangle (KI-WD-039, ADR-10235): a map with a separate Z extent
(`TerrainMap::with_world_depth`) or a grid origin (`with_grid_origin`) is placed from its `world_min` over
`world_width` by `world_depth`, density maps stretch over that rectangle, and cells of a map-edge grid are counted
per axis. A square map at the origin places bit for bit as before. The depth and the grid origin are not saved with
the level yet (KI-WD-003, KI-WD-004, format batch 3), so a host sets them after loading.

A runtime height edit (`ScatterField::heights_changed`) re-sits the rocks of every tile under it,
negative tile indices included, onto the ground placement reads under the field's origin, and
drops the tiles' background placements in flight so they are placed again on the new ground.

## The bake

`bake_scenery_colliders(set, inputs, origin, extent_of, settings)`:

1. `extent_of(mesh)` gives each mesh's `MeshExtent`: its footprint `[dx, dz]` and height at unit
   scale. `MeshExtent::from_asset` reads it from a `ScatterMeshAsset`'s LOD 0;
   `MeshExtent::from_bounds` takes glTF accessor bounds.
2. Classes that can never reach the threshold are not placed. This moves nothing else: cell
   streams are keyed by class name.
3. For each instance: `rise = height · scale · (1 − sink) · clamp(up.y, 0.2, 1)`. Only
   instances with `rise > threshold_m` are kept.
4. Radius `r = radius_per_scale · scale · sqrt(dx · dz)`, and top `= ground y + rise`. The
   sphere is centered at `(x, top − r, z)`, written in integer millimetres (rounded half away
   from zero). The list is sorted by `(x, z, y, r)` and de-duplicated.

| Setting | Default | Meaning |
|---|---|---|
| `threshold_m` | 0.7 | Rise above the ground that makes a collider |
| `radius_per_scale` | 0.4 | Radius per unit of `scale · sqrt(dx · dz)` |
| `clip_half_extent` | none | Keep `|x| ≤ hx` and `|z| ≤ hz` (the playable area) |
| `mirror_x` | false | Answer `−x` (a simulation frame that mirrors X) |

### Meshes with authored collision

One sphere per tree closes the air between its branches. When a scattered glTF carries
`collision_*` proxies ([Collision proxies](collision-proxies.md)), bake it with
`bake_scenery` instead (ADR-17161). It takes the same arguments plus the painted store and
`proxy_of(mesh)`, which answers a `SceneryProxy` (the cooked set and the mesh's `MeshSeat`) or `None`:

<!-- ignore-reason: a host fragment; the set, map inputs, extent lookup and asset server come from the host's own loading code -->
```rust,ignore
use regia_physics::authored_collision::{collider_from_set_scaled, load_authored_collision};

let set = load_authored_collision(&mut server, "assets/plants/tree.glb")?; // None: no proxies
let seat = MeshSeat::from_asset(&library["assets/plants/tree.glb"]);
let baked = bake_scenery(&scatter, inputs, &origin, None, extent_of, proxy_of, &settings)?;
for i in &baked.instances {
    let mesh = &baked.meshes[i.mesh as usize];
    if let Some((collider, _)) = collider_from_set_scaled(&mesh.set, false, i.scale) {
        commands.spawn((i.transform(), RigidBody::static_body(), collider));
    }
}
```

- An instance of a mesh with proxies is in `SceneryBake::instances` and has **no** sphere. All
  others are in `SceneryBake::spheres`, with the same bits as before.
- `SceneryProxyInstance` is the pose the field draws the instance in: buried by `sink` and the
  tilt gap, leaning along `up`, turned by its yaw, and scaled. `MeshSeat::from_asset` reads the
  seat from the library mesh the field draws.
- The threshold, the clip, the mirror and the painted instances apply as for spheres, so a mesh with
  proxies still needs its extent.
- Physics takes no scale from an entity's `Transform`. Build the collider at the instance's
  scale with `collider_from_set_scaled`, as above.
- Each set is stored once. Every instance adds 36 bytes to the bake, and one static body with one
  compound collider when you spawn it. 5000 trees of 10 capsules are one set, 180 KB of instances and
  5000 bodies that hold 50 000 capsules. On a large map, spawn the bodies only near what can hit them.

`SceneryCollider::sphere()` converts to metres as `mm / 1000` in `f64`, narrowed to `f32`. This
gives the same bits as parsing the three-decimal text of the value.

## The push-out query

`SphereBlockers::from_colliders(&colliders, SphereBlockerSettings::default())` sorts the
spheres by their bit patterns and buckets them on an XZ grid in a `BTreeMap`. Two hosts given
the same spheres in any order push in the same order, with the same bits. The query uses
plain `f32` arithmetic and `sqrt` only.

`push_out(x, z, feet_y, &body)` moves the body's XZ out of every blocking sphere:

- A sphere blocks while its top is more than `body.step` above the feet, and its bottom is
  below `feet_y + body.height`. Rocks under the step are walk-through.
- A sphere never supports the body. The body does not stand on a rock.
- The body ends at least `r + body.radius + body.skin` from each rock's axis. The move is capped
  at `max_push_m` per call (default 0.5), so a body that starts inside a rock walks out over a
  few calls. A body at the exact center is pushed toward +X.

| Setting | Default | Meaning |
|---|---|---|
| `bucket_m` | 16 | Bucket edge, metres |
| `bucket_margin_m` | 1 | Extra reach a sphere is bucketed with. At least the largest body radius plus skin |
| `max_push_m` | 0.5 | Largest move per call, metres |

`BlockedBody` has no default. The game supplies its body's `radius`, `height`, `step` and `skin`.

## `terrain.scatter_colliders`

Read-only, heavy. Reads a `.scatter.ron` under the project root and places it over the world's
`Terrain` map. It uses the terrain's holes and layer stack, and no density maps. It adds the
instances painted by hand on that terrain (`terrain.scatter_stroke`, the terrain's
`TerrainScatterPaint`) as `bake_scenery_colliders_with_painted` does. Then it bakes the colliders.

```json
{ "path": "maps/arena.scatter.ron", "anchor": [0.0, 0.0],
  "extents": { "rocks/boulder.glb": { "footprint": [1.6, 1.2], "height": 1.4 } },
  "default_extent": { "footprint": [1.0, 1.0], "height": 1.5 } }
```

| Param | Kind | Meaning |
|---|---|---|
| `path` (required) | string | A `.scatter.ron` under the project root |
| `entity` | integer | Terrain entity. Omit it for the lowest-entity-id terrain |
| `anchor` | `[x, z]` | World-anchored grid from this point. Omit it for the set's stored `placement_origin` (the map-edge grid for a v2 file) |
| `pin_altitude` | boolean | With `anchor`: pin the layer altitude range to this terrain's |
| `extents` | object | Mesh path → `{ footprint: [dx, dz], height }` |
| `default_extent` | object | The extent of every mesh not in `extents` |
| `threshold_m` | number | 0 to 1000, default 0.7 |
| `radius_per_scale` | number | 0 to 100, default 0.4 |
| `clip_half_extent` | `[hx, hz]` | Not negative |
| `mirror_x` | boolean | Default false |
| `painted` | boolean | Default true: bake the terrain's painted instances with the seeded ones. `false` bakes the seeded set alone |
| `authored` | boolean | Default true: a mesh whose cooked glTF has `collision_*` proxies answers with those. `false` fits a sphere to every mesh |
| `limit` | integer | Colliders listed, and authored instances listed, 0 to 4096 (default 64) |

The result:

```json
→ { "path": "maps/arena.scatter.ron", "entity": 4294967296, "origin": "world",
  "origin_source": "params", "anchor": [0.0, 0.0], "aligned": [32, 32], "altitude_range": null, "threshold_m": 0.7,
  "painted": 0, "count": 41, "digest": "0x3f0c9d1e8a2b4c55",
  "colliders": [[-30512, 4120, 512, 401]], "truncated": true,
  "authored": { "count": 12, "shapes": 120, "digest": "0x90b1c2d3e4f50617",
    "meshes": [{ "mesh": "assets/plants/tree.glb", "shapes": 10 }],
    "instances": [{ "mesh": 0, "translation": [-20.1, 0.4, 3.2], "rotation": [0.0, 0.38, 0.0, 0.92], "scale": 1.1 }],
    "truncated": true } }
```

- `origin` is `map_edge` or `world`.
- `origin_source` is `params` (the `anchor` param) or `set` (the set's stored `placement_origin`).
- `anchor` is the world anchor used (from the param or the set), or null for `map_edge`.
- `aligned` is the anchor's sample `[col, row]` in this terrain, or null. Null means rocks
  are not bit-stable across map sizes.
- `painted` is the number of painted instances of the set's classes the bake took (0 with
  `painted: false` or nothing painted). Only those that rise above `threshold_m` become colliders.
- `colliders` are `[x_mm, z_mm, y_mm, r_mm]`, sorted. `limit` shortens only this list.
- `authored` lists the instances that collide as their mesh's own proxies; they have no entry in
  `colliders`. `shapes` counts the shapes over all of them, `instances[].mesh` indexes `meshes`, and
  `limit` shortens only `instances`. `assets.collision_report` shows one mesh's shapes. The seat comes
  from the cooked model's LOD 0 vertices, so a host that draws another mesh for the path should
  bake with `MeshSeat::from_asset`. A path that is no cooked asset has no proxies.
- `count` and `digest` cover all spheres. The digest is FNV-1a 64 over the four `i64` values
  of each collider, little-endian.

To check that a backdrop moves no collider, call the method on both maps with the same `anchor`
and a `clip_half_extent` one sample inside the smaller map. The digests must match.

Errors:

| Code | When | Fix |
|---|---|---|
| `F0002` | A parameter has the wrong shape or range, or `pin_altitude` is given without `anchor` | Fix the parameter |
| `F0003` | No project root, or no `Terrain` (or the named entity has none) | Run in an app with a project and a terrain |
| `scatter_rules_read` | The path is not a `.scatter.ron` or cannot be read | Name a `.scatter.ron` under the project root |
| `scatter_rules_invalid` | The set does not parse | Fix the file; `terrain.scatter_rules` shows it |
| `scatter_colliders_authored` | The collision set or drawn mesh of a scattered glTF does not read | Cook again, check it with `assets.collision_report`, or pass `authored: false` |
| `scatter_colliders_extent` | A mesh has no extent and there is no `default_extent` | List it in `extents` or pass `default_extent` |
| `scatter_colliders_place` | A class names a density map, which the method does not load | Bake from the host with `bake_scenery_colliders` and the maps |
