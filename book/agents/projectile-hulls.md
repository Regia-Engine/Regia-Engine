# Projectile hulls

`detsim.projectile_hull_cast` casts a sphere from `from` to `to` against convex hull parts.
The hit is the first contact of the sphere's centre with the planes grown by `radius`. A radius
of 0 is a ray. The point in the answer is the sphere centre, and `t` is the fraction of the
segment. Equal fractions keep the earlier hull, then the earlier part. A rewind uses
that same order.

`hulls` holds 1 to 32 bodies. Each names `body`, an optional `pos` (default origin) and an
optional unit `rotation` (`[x, y, z, w]`, default identity). `parts` holds 1 to 16 pieces. A
piece is either `{ "center", "half" }` (an axis-aligned box) or `{ "planes": [[nx, ny, nz, w], ...] }`
with unit outward normals, at most 64 planes. Optional `bound_center` and `bound_radius` on a
plane part reject a definite miss; omit them and the part is not rejected by a sphere.

`solid` chooses the test. `"planes"` (the default) uses the faces. `"bounds"` uses each part's
bounding sphere, so a shot through a gap between parts can still hit. `ignore_body` skips one
body id.

`rewind` is `{ "frac" }` in `[0, 1)`. The cast records each hull at `pos` on tick 0 and at
`next_pos` on tick 1, then uses the blended pose. `next_pos` is required with `rewind` and is
not accepted without it. `solid` `"bounds"` cannot be combined with `rewind`. The answer's
`source` is `"history"` for a rewind and `"scan"` otherwise. `hit` is null when nothing is hit.

```text
detsim.projectile_hull_cast {"from":[0,0,5],"to":[0,0,-5],"radius":0.05,"hulls":[{"body":1,"parts":[{"center":[0,0,0],"half":[1,1,1]}]}]}
```

```json
{"jsonrpc":"2.0","id":1,"method":"detsim.projectile_hull_cast","params":{"from":[0,0,5],"to":[0,0,-5],"radius":0.05,"hulls":[{"body":1,"parts":[{"center":[0,0,0],"half":[1,1,1]}]}]}}
```

That call hits the near face of the unit box. `t` is about 0.395, the centre's z is about 1.05,
the normal is +Z and `plane` is 4.

A sphere that already overlaps a part reports `t` 0 and the nearest face only when the motion
goes into that face. Moving out, or not moving, is a miss. Capsules, triangle meshes and height
fields are not tested.

| Error code | When |
|---|---|
| `projectile_hull_bad_input` | A field is missing or has the wrong shape, a number is not finite, a coordinate is outside 1e9, `radius` or a half extent is negative, a rotation or a plane normal is not unit, `rewind.frac` is outside `[0, 1)`, `next_pos` does not match `rewind`, or `solid` `"bounds"` is combined with `rewind`. `data.field` names the field. |
| `projectile_hull_limit` | More than 32 hulls, more than 16 parts on one hull, or more than 64 planes on one part. |

## Check it

```sh
cargo test -p regia_phys_core --lib query::sphere_entry
cargo test -p regia_phys_core --lib history::tests
cargo test -p regia_detsim --lib projectile::hull_scan
cargo test -p regia_agent_sim --lib det_projectile_hull
```
