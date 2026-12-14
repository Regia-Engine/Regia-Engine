# Physics core: unified queries and `floor_under`

`regia_phys_core::query` answers ray casts, shape casts, overlaps, closest points and multi-level
floor lookups over static geometry and bodies together. Every answer is deterministic: the same
inputs give the same hits, in the same order, with the same float bits, in `Mode::Strict` and
`Mode::Fast`, on any worker count and on x86-64 and aarch64. Queries take `&self` and never change
saved world state. This page is for hosts and agents that call the queries directly; there is no
agent-protocol method of its own yet (host-owned surface).

## Unified queries

`UnifiedQueryWorld::new(&statics, &bodies)` joins a `StaticQueryBackend` (usually a
`StaticScene`) and a `BodyQueryBackend` (`BruteForceBodyBackend` over a `World`,
`SliceBodyBackend` over explicit `BodyEntry` records, or `EmptyBodyBackend`). The four query
families each have `*_into`, `*_all` and a single-answer form:

| Query | Input | `fraction` means |
|---|---|---|
| `ray_cast_*` | `RayInput` (segment or origin + direction + range) | ray parameter `t` |
| `shape_cast_*` | `ShapeCastInput` (sphere, capsule, hull or compound of convex children) | cast parameter `t` |
| `overlap_*` | `OverlapQuery` | always `0.0` |
| `closest_point_*` | `ClosestPointInput` | distance in meters |

`QueryFilter` selects statics and bodies, body types, a layer mask, one excluded id on each side
and an optional custom hook.

### Hit order and identity

Results are sorted by `QueryHit::cmp_order`, a total order over six keys:

1. `fraction` (`det_cmp`: `-0.0 == +0.0`, NaN last),
2. `source` (static before body),
3. `stable_id`,
4. `child_id`: the compound child that holds a hit mesh triangle, else `NO_CHILD_ID`,
5. `feature_id`: a triangle id, a hull face, a capsule feature, or the child index for a convex
   compound child,
6. `query_child_id`: the child of a compound query shape that produced the hit, else
   `NO_CHILD_ID`.

Two different hits never compare equal, so the order never depends on traversal order. This needs
unique `stable_id`s: add statics with `StaticScene::try_push_shape_with_layer` or
`StaticScene::try_push_triangle_source_with` when ids come from content (they return
`StaticSceneError::DuplicateId`); the plain `push_*` methods assume uniqueness and assert it in
debug builds. `QueryHit` snapshots are version 2; version 1 snapshots are refused.

## Simple and complex query geometry

A shape can carry a second, more detailed shape for queries only: `ShapeDef.query_geometry` in
`regia_phys_core`, `Collider.query_shape` in `regia_physics`. A doorway whose collider is a solid
box can carry the frame (a compound of four bars) as its query geometry, so the simulation stays
cheap while a line-of-sight ray goes through the opening.

- `QueryFilter.geometry` picks which one a query tests: `QueryGeometry::Simple` (the default) tests
  `geometry`, `QueryGeometry::Complex` tests `query_geometry` where a shape has one and falls back
  to `geometry` where it has none. Under `Complex` the broad-phase cull box of such a shape is the
  union of both shapes' boxes.
- Mass, inertia, contacts and CCD always use `geometry`; the query geometry never collides.
- `query_geometry` must stay within `MAX_QUERY_GEOMETRY_OVERHANG` (1 m) of the simple shape's
  box; `validate_body` refuses it otherwise (`BodyError::QueryGeometryOutOfBounds`), and refuses
  a half-space on either side. In `regia_physics`, an out-of-bounds `query_shape` is skipped with a
  warning and complex queries use the collider's shape.
- A hit does not change form: whether the complex geometry answered is
  `geometry == Complex && world.has_query_geometry(id)` (`PhysicsWorld::has_query_shape(entity)`
  on the facade). Agent queries report it per hit as `used_complex`.

The same ray cast both ways through the agent protocol, at a 2 m wall whose `query_shape` has a
0.6 m opening at its center and a second wall 3 m behind it. `physics.raycast` with the default
geometry stops on the first wall:

```json
{ "origin": [0, 0, -5], "direction": [0, 0, 1] }
→ { "hit": { "entity": 4294967296, "point": [0, 0, -0.1], "normal": [0, 0, -1],
             "distance": 4.9, "used_complex": false }, "count": 1 }
```

`physics.raycast` with `geometry: "complex"` passes the opening and stops on the back wall, which
has no query shape:

```json
{ "origin": [0, 0, -5], "direction": [0, 0, 1], "geometry": "complex" }
→ { "hit": { "entity": 4294967297, "point": [0, 0, 2.9], "normal": [0, 0, -1],
             "distance": 7.9, "used_complex": false }, "count": 1 }
```

The same complex ray 0.8 m to the side hits a bar of the frame, and `used_complex` is `true`.
`physics.overlap` and `physics.closest_point` take the same `geometry` param; `physics.overlap`
lists the entities whose query shape answered in `used_complex`.

## Query-only colliders

`ShapeRole::QueryOnly` (`ShapeDef.role`; `Collider.role = ColliderRole::QueryOnly` on the facade)
makes a shape that queries find and the simulation ignores: a camera-blocking volume, a
line-of-sight blocker, a click target.

- It never enters the simulation's pair search (the broad phase skips it), so it raises no
  contact, hit or sensor event and pushes nothing.
- It adds zero mass and inertia, and CCD skips it. A dynamic body whose only shape is query-only
  still falls under gravity; attach query-only shapes to static or kinematic bodies.
- Ray casts, shape casts, overlaps and closest points find it like any shape.
- Filter rule: a query tests only the shape's `category_bits` (its layer) against the query's
  mask; the shape's own `mask_bits` (its layer's collision row) are ignored, as a query-only
  shape collides with nothing.
- `is_sensor = true` (`Collider.sensor`) together with `QueryOnly` is refused
  (`BodyError::SensorAndQueryOnly`; the facade skips the collider with a warning).

Create one through the agent protocol with `scene.add_component` and a `Collider` value that sets
`role` (and `query_shape` for complex geometry); `scene.get_entity` shows both fields.
`physics.stats` counts them in `query_only_shapes` and `complex_query_shapes`. Worlds without
either feature save, load and hash exactly as before; one with them writes an extra `QGEO`
snapshot section.

## `floor_under` and the rule family

`LayeredGround::floor_under_with(xz, y, &rule, bodies, mode)` returns the floor under a point as a
`FloorSample` (`y`, `normal`, `kind`, `layer`, `hit_id`, `rule`). `FloorUnderParams` documents the
exact operation order; the parts hosts trip over:

- The search band is `[y - search_below, y + search_above]`, inclusive at both ends, including the
  zero-width band (`search_above = Some(0.0)`, `search_below = 0.0`).
- `search_below = f32::INFINITY` is unbounded for terrain, static surfaces and every body backend
  that reports `BodyQueryBackend::column_extent` (all backends in `regia_phys_core` do). A custom
  backend that keeps the default `column_extent` is probed only to
  `min(y + above, 0) - UNREPORTED_BODY_PROBE_DEPTH_M`.
- A hook (`FloorUnderRule::with_hook`) picks from the candidate list; its answer is always tagged
  `FloorRule::CustomHook`.
- The default rule (`FloorUnderRule::REGIA`) takes the exact legacy fast path, bit for bit.

Each call opens the `phys_core.query.floor_under` trace span.

### Height conventions

Every `FloorQuery` takes the height of the thing standing on the floor, but adapters differ in
what that is: `LayeredGround` and `OnFootFloorQuery` take the feet height, `CompatFloorQuery`
takes the waist height (feet + `BODY_REACH_M`). `regia_world_geom::compat::onfoot::resolve_feet_on_floor`
passes the feet height through unchanged; wrap a waist-height query in `WaistReachFloorQuery` to
use it there.

## Ground rays, landings and line of sight by ground rule

The landing check, ground ray, thrown arc, shell burst and sampled line of sight take a
`FloorQuery` and a `GroundRule` (ADR-14919). `GroundRule::Layered` (the default) reads
`floor_under` at the query point's height, so passages and decks count. `GroundRule::RawGrid`
reads `raw_ground`, the bare heightfield, and keeps the answers a lockstep game already ships on.
No tuned number has a default: pass your own, or the `compat_fixture()` values in tests.

A shot's ground hit, marched in 2 m steps over any floor query:

<!-- ignore-reason: fragment: `floor`, `eye` and `aim` are the caller's floor query and shot -->
```rust,ignore
use regia_phys_core::query::closed_form::{GroundHitParams, ground_hit};
use regia_phys_core::query::floor::GroundRule;

let march = GroundHitParams { min_range_m: 1.0, first_t_m: 2.0, step_m: 2.0, tolerance_m: 0.15 };
let hit = ground_hit(&floor, GroundRule::Layered, eye, aim, 120.0, &march);
if hit.hit {
    // `hit.point` is on the floor: a deck under the shot stops it; `RawGrid` would pass through.
}
```

A line of sight that sees along a passage instead of being blocked by the hill above it:

<!-- ignore-reason: fragment: `floor`, `viewer` and `target` are the caller's floor query and points -->
```rust,ignore
use regia_detsim::ai::{LineOfSight, SampledLos};
use regia_phys_core::query::floor::GroundRule;
use regia_world_geom::GroundLos;

let los = GroundLos {
    floor: &floor,
    rule: GroundRule::Layered,
    params: SampledLos { step_m: 4.0, clearance_m: 2.0 },
};
let can_see = los.clear(viewer, target);
```

`SampledLos::clear` takes a plain height closure when there is no floor query. The ray-against-body
tests (`capsule_hit`, `hull_hit`, `sphere_hit`) are closed forms whose radius grows with range or
which work in plan view; a host that only needs a shape cast uses the unified queries above.

## Checking the bits

```sh
cargo test -p regia_phys_core --test unified_queries --test unified_compound_identity \
  --test floor_body_band --test phys_unified_queries_golden
cargo test -p regia_world_geom --test phys_core_bridge --test feet_floor_height
cargo test -p regia_world_geom --features fixtures --test compat_contract landing_ los_
```

`phys_unified_queries_golden` locks canonical words (signed zeros folded together) and raw-bit
companions (`FloatRule::Raw`, every returned float bit) for the same scenarios. Run it on x86-64
and aarch64; a changed word is a determinism break, not a golden to re-bless.
