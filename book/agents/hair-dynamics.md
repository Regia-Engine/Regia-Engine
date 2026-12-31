# Hair dynamics

Simulate the guide curves of a groom attached with
[`render.hair_strands_set`](hair-strands.md). The drawn fibers follow the simulated
guides. The app must add `regia_framework::hair::HairSimPlugin`; `installed` in every
result says whether it did.

| Method | Parameters | Result |
|---|---|---|
| `hair.sim_get` | `entity`, `guide?` (index; adds `points`) | the settings and state below |
| `hair.sim_set` | `entity` and any of `enabled`, `step_hz`, `stiffness`, `tip_stiffness`, `damping`, `air_drag`, `gravity`, `rest_down`, `hit_radius`, `teleport_distance`, `wind_scale`, `colliders`, `reset` | the settings and state below |

`hair.sim_set` changes only the fields it is given. The first call adds the `HairSim`
component with the defaults. When one field is refused, nothing changes. Scene files do
not store the component.

## Settings

| Field | Range | Default | Meaning |
|---|---|---|---|
| `enabled` | bool | `true` | `false` draws the authored shape and frees the solver |
| `step_hz` | 15 to 240 | 60 | Solver steps per second |
| `stiffness` | 0 to 1 | 0.08 | Pull toward the rest shape per step, at the root |
| `tip_stiffness` | 0 to 1 | 0.02 | The same at the tip; linear in between |
| `damping` | 0 to 1 | 0.05 | Share of the motion relative to the head lost per step |
| `air_drag` | 0 to 100 | 1 | How strongly the air carries the hair, 1/s |
| `gravity` | vector | `[0, -9.81, 0]` | World gravity, m/s² |
| `rest_down` | vector | `[0, -1, 0]` | Down direction in groom space for which the hair was authored |
| `hit_radius` | 0 to 0.1 | 0.002 | Collision radius of a guide point, m |
| `teleport_distance` | 0.001 to 1000000 | 2 | A root jump this far beyond its steady motion carries the hair along, m |
| `wind_scale` | 0 to 100 | 1 | Multiplies the wind at the groom |
| `colliders` | up to 32 | none | `{entity?, offset?, radius, tail?}`; replaces the whole list |
| `reset` | bool | | `true` returns the hair to its rest shape |

A collider without `tail` is a sphere; with `tail`, a capsule from `offset` to
`offset + tail`. It rides `entity`, or the hair entity when that is left out. It is
skipped while its entity does not exist.

## State

`groom` says whether the entity has a groom, and `running` whether a solver is bound.
`guides` and `point_count` give its size, `steps` the steps since it started and
`max_deflection` the largest distance of a point from its rest position in meters.
`wind` is the air velocity of the last step in m/s, after `wind_scale`. `error` is
`null`, or the reason the settings or the last step were refused. `points` lists one
guide's points from root to tip in groom space.

Let the head push the hair and slow the sway:

```json
{"method":"hair.sim_set","params":{"entity":4294967297,"damping":0.12,"colliders":[{"entity":4294967298,"offset":[0,0.08,0],"radius":0.1}]}}
```

Read guide 0:

```json
{"method":"hair.sim_get","params":{"entity":4294967297,"guide":0}}
```

Step the game before reading: the solver binds and moves in fixed updates.

## Errors

A missing entity, a missing collider entity, or `guide` without a running solver returns
`F0003`. A value out of range, an unknown field or a `guide` past the end returns
`F0002`. `hair_sim_not_installed` means the app does not add `HairSimPlugin`.

See [Rendering a hair groom](../user-guide/hair-strands.md#hair-that-moves) for tuning,
wind, bakes and limits.
