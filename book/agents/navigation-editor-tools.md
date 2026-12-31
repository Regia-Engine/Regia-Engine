# Navigation editor tools and crowd air control

These methods are the editor side of off-mesh links and nav areas, plus in-flight control of the crowd's
ballistic link crossings (ADR-11424). See [off-mesh links](navigation-links.md) for what a link does at run time
and [link queues, road lanes, triangle areas and link files](navigation-authoring.md) for the run-time loaders.

## The nav document

A level's authored links live in two places, and the tools write both:

- **Links** go into a `.navlinks.ron` file (format: `docs/formats/navlinks-ron.md`), which
  `NavAuthoredLinksPlugin` loads at run time (`nav.set_link_files`).
- **Anchors** are `NavLinkAnchor` components on level entities. The link starts at the entity and lands at the
  anchor's `to`, stored relative to the entity, so moving the entity moves the link. The level save writes them.

`editor.nav_links` reads both halves back.

## Placing a link

`editor.nav_place_link` reads the file (a missing file starts empty), checks the new link, appends it and
rewrites the file atomically at `format_version` 1. A relative `path` is under the open project; an absolute one must lie in it or in the temp directory
(`path_outside_project`).

```json
{ "path": "levels/yard.navlinks.ron", "from": [-1.5, 0, 0], "to": [1.5, -2, 3], "kind": "drop",
  "bidirectional": false, "user_id": 7 }
→ { "path": "/work/game/levels/yard.navlinks.ron", "index": 0, "count": 1,
    "link": { "index": 0, "from": [-1.5, 0, 0], "to": [1.5, -2, 3], "kind": "drop", "bidirectional": false,
              "user_id": 7, "area": 0, "flags": 1, "radius": 2, "cost_scale": 1, "enabled": true, "duration": 0 },
    "undo_depth": 1 }
```

Every field but `path`, `from` and `to` is optional, with the defaults of a new link: `kind` (`jump`, `drop`,
`climb`, `teleport`, or `custom` with `custom`), `bidirectional`, `user_id`, `area`, `flags`, `radius`,
`cost_scale`, `enabled` and `duration`. The placement is one undo step. Undo writes back the text the file had before,
and removes the file when the placement created it. A saved level stays clean, because the file is already on disk.

## Placing an anchor

`editor.nav_place_anchor` takes the same link fields without `path`. It spawns an entity named "Nav link" at the
take-off point `from`, with a `NavLinkAnchor` that lands at `to`. The new entity is selected, and the placement is
one undo step.

```json
{ "from": [4, 0, 0], "to": [4, 3, 0], "kind": "climb", "user_id": 11, "flags": 2 }
→ { "entity": 4294967310, "guid": "6f1c…", "name": "Nav link", "to_local": [0, 3, 0], "undo_depth": 2 }
```

The Create menu's Nav link entry (`editor.create_entity { kind: "nav_link" }`) places a default anchor at the
viewport focus. This method places one between two chosen points.

## Reading the document back

```json
{ "path": "levels/yard.navlinks.ron" }
→ { "path": "/work/game/levels/yard.navlinks.ron",
    "links": [ { "index": 0, "from": [-1.5, 0, 0], "to": [1.5, -2, 3], "kind": "drop", "bidirectional": false,
                 "user_id": 7, "area": 0, "flags": 1, "radius": 2, "cost_scale": 1, "enabled": true,
                 "duration": 0 } ],
    "anchors": [ { "entity": 4294967310, "from": [4, 0, 0], "to": [4, 3, 0], "kind": "climb",
                   "bidirectional": true, "user_id": 11, "area": 0, "flags": 2, "radius": 2, "cost_scale": 1,
                   "enabled": true, "duration": 0 } ] }
```

Without `path`, `links` is empty and `path` is `null`. Anchor points are in file metres: the entity's own
transform, as the level saves it.

## Per-triangle area paint

`NavSurface` gives every triangle of a collider one nav area. `NavTrianglePaint` gives single triangles their own:
a list of `(triangle, area)` rows on the collider's entity. `editor.nav_paint_triangle` adds a row, or replaces the
row for the same triangle, as one undo step:

```json
{ "entity": 4294967301, "triangle": 3, "area": 9 }
→ { "entity": 4294967301, "triangle": 3, "area": 9, "painted": 1, "undo_depth": 3 }
```

Triangles are numbered from 0 in the collider's own order: the order in which the nav cook and the run-time nav
geometry read them. A box has 12 triangles. The entity must have a static `RigidBody` and a non-sensor box, mesh or
heightfield `Collider`, matching the streaming cook's filter. The streaming cook (`regia cook`) starts from the
collider's `NavSurface` area (0 without one), applies the rows, and hands the areas to
`NavTileCache::build_with_triangle_areas`. The painted triangle's cells, its polygons and the cooked nav cells keep the
id, and a `NavAreaZone` still paints over it. A malformed `NavTrianglePaint`, a triangle number past the collider's
triangle count, or an area past 63 fails the cook with a message. Like `NavSurface`, only the streaming cook reads the
paint: a navmesh built at run time from colliders does not. The cooked nav cell format is unchanged.

## Crowd air control

With jump arcs on (`NavCrowdConfig::link_arcs`), a Jump or Drop crossing follows a parabola that is fixed at
take-off. `nav.crowd_set_air_control` turns on air control (`regia_nav::NavAirControl`). The body is then integrated
one fixed step at a time under gravity. An agent's lateral input changes its horizontal velocity, up to `max_speed`
or the take-off speed if that is higher. The crossing ends where the body comes down on a polygon, so steering moves
the landing.

```json
{ "enabled": true, "acceleration": 6, "max_speed": 6 }
→ { "enabled": true, "acceleration": 6, "max_speed": 6, "collide_agents": true, "max_fall": 20,
    "flight_collisions": 0 }
```

`nav.crowd_set_air_input` sets one agent's input. Only X and Z are used, and the length is clamped to 1. The input
holds until it is changed. The reply shows the agent's flight now, which is `null` on the ground:

```json
{ "id": 3, "input": [0, 0, 1] }
→ { "id": 3, "input": [0, 0, 1],
    "flight": { "position": [0.4, 0.38, 0.6], "velocity": [4.7, -0.9, 2.1], "seconds": 0.35, "steps": 21,
                "collisions": 0, "last_hit": null },
    "state": "off_mesh_link" }
```

A collision stops the body's horizontal motion for the rest of the flight (the input is ignored until it lands), and the body falls:

- **A wall**: the body moves into the footprint of a polygon whose top is more than 1 mm above it, unless the
  remaining rising ballistic segment reaches that surface height inside the polygon or inside a polygon reached from
  it by same-height portals (within 1 cm), or the step descends across its top from above inside its footprint — for
  example the side of a ledge, a raised block, a low overhang above the jump's apex (even one within `max_climb` of
  the landing), or a descending re-entry below a landing polygon's top. The take-off floor is the exception: a
  polygon at the take-off height is not a wall while the body is less than the mesh's `max_climb` below it, so a level
  drop crosses polygon borders on the floor it leaves.
- **An agent**: the body's cylinder overlaps a standing agent's cylinder (`collide_agents`, on by default). Agents
  crossing links and dormant agents do not count.

Each collision sets `last_hit` (`wall` or `agent`) and counts in `collisions` and in the crowd's
`flight_collisions`. A body that comes down off its planned landing polygon replans from where it lands. A body that
falls `max_fall` metres below the link's lower end with nothing under it is put on the nearest polygon.

With no input and nothing in the way, the body follows the arc and lands at its end (including a tangent apex landing
on speed-limited upward jumps). With air control off, the crowd steps exactly as before. The mode latches when each
crossing starts: turning air control on does not restart a crossing already under way on a fixed arc, and turning it
off lets a flight already under way finish with no input. The flight uses fixed steps, closed-form kinematics and
deterministic polygon traversal, so two runs give the same `NavCrowd::digest`. In Rust, `CrowdAgent::flight()` returns
the same `NavFlight` that the reply shows.

## Error codes

| Code | Meaning |
|---|---|
| `nav_tool_path` | The path is not a `.navlinks.ron` file, or it is relative with `..` or with no project open. |
| `nav_tool_io` | Reading or writing the file failed. |
| `nav_tool_no_level` | No edit world (no type registry). |
| `nav_tool_entity` | No entity with that id. |
| `nav_tool_no_collider` | The entity has no static `RigidBody` with a non-sensor box, mesh or heightfield collider to paint. |
| `nav_tool_triangle` | The triangle number is past the collider's triangles. |
| `nav_tool_area` | The area id is past 63. |
| `nav_invalid_link` | The link has a non-finite point, a radius or cost scale `<= 0`, or a bad duration. |
| `nav_link_parse` | The existing `.navlinks.ron` file is not valid RON for the format. |
| `nav_link_version` | The existing file has `format_version` 0 or a version newer than this build reads. |
| `nav_invalid_crowd_config` | An air control value is out of range (`data.reason`). |
| `nav_invalid_input` | The air input is not finite (`data.reason`). |
| `nav_unknown_agent` | No crowd agent with that id (`data.reason`). |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.nav_links
editor.nav_paint_triangle {"entity": 4294967301, "triangle": 1, "area": 1}
editor.nav_place_anchor {"from": [], "to": [], "radius": 1.0, "duration": 1.0}
editor.nav_place_link {"path": "<path>", "from": [], "to": [], "radius": 1.0, "duration": 1.0}
```
