# Physics contact queries and report-only contacts (agents)

A game that applies its own collision response needs the contacts, not the solver's answer.
`regia_physics` exposes the narrow phase's manifolds as geometry-only queries (ADR-16082). They use
the same pair functions as the physics step for normals and separations. For a sphere contained in a
hull, the query adapter reconstructs witnesses on the two surfaces without changing solver anchors
(ADR-16159):

- **Overlap with contacts:** `WorldQueries::overlap_contacts(shape, pose, options, filter)` and
  `collider_contacts(entity, ...)` return every overlapping collider with its manifold.
- **Sweep with contacts:** `WorldQueries::sweep_contacts(shape, from, direction, max_distance, options,
  filter)` returns the time of impact, the impact normal, witness points and the manifolds at the
  impact pose. `SweepOptions::all_hits` returns every hit in time-of-impact order.
- **Signed distance:** `WorldQueries::signed_distance(shape, pose, max_distance, filter)` and
  `closest_signed_distance` return the distance (negative when overlapping), the separating normal
  and both witness points.
- **Batches:** `overlap_contacts_batch`, `sweep_contacts_batch` and `signed_distance_batch` run
  chunks of queries on the task pool and return results in input order, identical to the serial
  calls at every worker count.
- **Report-only contacts:** `PhysicsWorld::set_report_only_rules(ReportOnlyRules)` marks collider
  pairs, or layer groups, as report-only. Their manifolds are computed at the start of each physics
  step, before the solver, and read from `PhysicsWorld::reported_contacts()`. The solver applies no
  response to those pairs. The contact pre-solve hook (keep or drop a contact) is unchanged.

## Conventions

- **Normal:** a manifold normal points from the query shape to the other collider (in
  `reported_contacts`, from side A, the lower collider handle, to side B).
- **Separation:** negative is penetration; `ContactPoint::depth()` is `max(-separation, 0)`.
  `point` is the midpoint of `on_query` and `on_other`, the two surface witnesses. Against a
  triangle mesh or a height field the separation is geometric: the solver's mesh rest offset
  (`LINEAR_SLOP`, 5 mm, the gap the step keeps above meshes) is added back.
- **Order:** results are sorted by collider handle, then by query part and other part (compound
  shapes), then by point index. The order is the same on every machine and at every worker count.
- **Feature ids:** each point carries the narrow phase's feature id, stable while the same
  features touch; against a triangle mesh or a height field `triangle_index` names the triangle.
- **Triangle seams:** the mesh narrow phase filters internal-edge contacts for shallow contacts.
  A shape that sinks deep across a seam between two triangles (seen with a capsule of radius 0.3 m
  sunk 0.1 m) can also get a manifold from the neighbor triangle with an edge normal; the physics
  step runs the same narrow phase. Use the deepest manifold, or the one whose normal is closest to the surface
  normal, when that matters.
- **Margin:** `ContactQueryOptions::margin` (default 0, at most 0.02 m) also reports points that
  are separated by up to that distance.
- **Groups:** `ReportOnlyRules::groups` is a layer bit mask. A pair is report-only when either
  collider's membership has a bit in it. Without a `PhysicsLayers` table every collider's
  membership is all bits, so any nonzero mask covers every pair. Rules act per body pair: two
  colliders on the same pair of bodies share their mode.
- **Backend:** contact queries run on the default `phys_v2` backend. The legacy `rapier` feature
  returns `ContactQueryError::Unsupported` and ignores report-only rules.

## Discovery

Read this guide through `agent.guide` with `topic: "physics-contact-queries"`. `agent.schema` with
one of the method names below returns its parameters and contract.

## Methods

| Method | Tool | Permission | Purpose |
|---|---|---|---|
| `physics.overlap_contacts` | `physics_overlap_contacts` | read | Every collider overlapping a shape, with manifolds. |
| `physics.sweep_contacts` | `physics_sweep_contacts` | read | First hit (or all hits) of a swept shape, with the manifolds at impact. |
| `physics.signed_distance` | `physics_signed_distance` | read | Signed distance and separating normal to the nearest collider (or all within range). |
| `physics.report_only` | `physics_report_only` | read | The report-only rules and the manifolds reported at the start of the last step. |
| `physics.report_only_set` | `physics_report_only_set` | play | Replace the report-only rules. |

Query shapes are `{ kind: "box", half_extents: [x, y, z] }`, `{ kind: "sphere", radius }` or
`{ kind: "capsule", half_height, radius }`. Every query takes `position` (required), `rotation`
(`[x, y, z, w]`, default identity) and `exclude_sensors` (default `true`).

### `physics.overlap_contacts`

Parameters: `shape`, `position`, `rotation`, `margin` (meters, default 0), `exclude_sensors`.

```json
{ "method": "physics.overlap_contacts",
  "params": { "shape": { "kind": "sphere", "radius": 0.5 }, "position": [0, 0.4, 0] } }
```

Result: `{ contacts: [{ entity, collider, query_part, other_part, normal, points: [{ point,
on_query, on_other, separation, feature_id, triangle_index }] }], count }`. `collider` is the
handle as `[index, generation]`.

### `physics.sweep_contacts`

Parameters: `shape`, `position`, `rotation`, `direction` (required), `max_distance` (default 100),
`all` (default `false`), `margin` (manifold margin at impact, default 0.01), `exclude_sensors`.

```json
{ "method": "physics.sweep_contacts",
  "params": { "shape": { "kind": "sphere", "radius": 0.5 }, "position": [0, 3, 0],
              "direction": [0, -1, 0], "max_distance": 10, "all": true } }
```

Result: `{ hits: [{ entity, collider, toi, normal, on_query, on_other, manifolds: [...] }], count }`.
`toi` is the distance traveled to the impact along the normalized direction. A shape that starts
in contact reports `toi` 0.

### `physics.signed_distance`

Parameters: `shape`, `position`, `rotation`, `max_distance` (default 10), `all` (default `false`),
`exclude_sensors`.

```json
{ "method": "physics.signed_distance",
  "params": { "shape": { "kind": "sphere", "radius": 0.5 }, "position": [0, 0.4, 0], "all": true } }
```

Result: `{ results: [{ entity, collider, distance, normal, on_query, on_other }], count }`.

### `physics.report_only` and `physics.report_only_set`

`physics.report_only` takes no parameters. `physics.report_only_set` takes `groups` (layer bit mask,
default 0) and `pairs` (`[[entity, entity], ...]`, default none) and replaces the rules; the change
applies from the next physics step, and contacts the solver already holds for affected bodies are
dropped then.

```json
{ "method": "physics.report_only_set", "params": { "pairs": [[4294967310, 4294967311]] } }
```

```json
{ "method": "physics.report_only", "params": {} }
```

Both return `{ groups, pairs, contacts: [{ entity_a, entity, collider, query_part, other_part,
normal, points }], count }`, where `entity_a` is side A of the pair and `entity` side B.

## Errors

| Code | When |
|---|---|
| `F0002` | A missing or malformed parameter (shape, vectors, rotation, margin, pairs). |
| `F0003` | No `PhysicsWorld` in the app (add `regia_physics::PhysicsPlugin`). |
| `contact_invalid_shape` | The query shape could not be built or is not convex. |
| `contact_invalid_input` | A pose, direction or distance is not finite or is negative. |
| `contact_unknown_entity` | A `pairs` entity has no live collider. |
| `contact_unsupported` | The app runs the legacy `rapier` backend, which has no contact queries. |

## Cost

On the bench scene (a 129 × 129 height field and 300 static boxes, spheres and hulls), a batch of
200 query shapes per tick is measured by
`cargo bench -p regia_physics --bench contact_query`; the numbers are in the release notes.

For the ECS-free host API and reusable per-query buffers, see [Batched collision contacts](physics-contact-batch.md).
