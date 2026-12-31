# Hover on layered trimesh (`detsim.hover_layered`)

Lockstep hover stands on triangle floors, stops at an opt-in ceiling, rides a moving body
floor, and reports a host surface tag (ADR-15612). Queries go through
`regia_phys_core::query::layered::LayeredGround` and the hover step in
`regia_phys_core::hover`. Untagged queries with no ceiling gap keep the historical floor
bits.

## Rust API

### `SurfaceTag` (`regia_phys_core::query::floor`)

Host classification of one floor triangle or body floor. The `u16` on `Ground` and `Hazard`
is a host id. The engine stores it and does not apply damage, friction, or a name.
`Ground(0)` is the untagged floor every existing query reports. `Opening` is not a support.

- `supports` is false only for `Opening`.
- `is_untagged` is true only for `Ground(0)`.
- `fingerprint_bytes` is three bytes: class `0` ground, `1` hazard, `2` opening, then the
  little-endian id (zeros for an opening).
- `DetState` tag `surftag\0`, version 1. `StateHash` mixes the class, then the id.

### `FloorMotion`

Centre-of-mass linear velocity (`linear`, world x then y then z, metres per second) and a
host `tag`. Hover rise reads `linear[1]` only. A rotating platform's rim speed is not
derived; a host that needs it overrides `BodyQueryBackend::floor_motion`. The engine does
not read `user_data` for a tag. `stationary` is zero velocity and `Ground(0)`.
`from_linear` keeps that tag. `DetState` tag `flrmotn\0`, version 1.

### `FloorQuery::surface_tag`

Default returns `Ground(0)`. The tag is not part of `FloorSample`'s hash or snapshot.

### `BodyQueryBackend::floor_motion`

Default returns `FloorMotion::stationary()`. `BruteForceBodyBackend` returns the live
body's linear velocity and `Ground(0)`. The stable id is the body slot index.

### `LayeredGround`

- `with_surface_tags` attaches a side slice indexed by dense triangle id. The slice is not
  stored in `StaticTri` and does not change the `stattris` v2 bytes. A short slice reads as
  `Ground(0)` past its end. Floor, nearest and rest selection skip tags that do not support
  only while a slice is attached. When every in-reach floor still supports, the chosen
  triangle matches the untagged selector.
- `with_ceiling_gap(gap)` opts into a body-origin ceiling. `0.0` lets the origin meet the
  ceiling. A non-finite gap is ignored. The limit is `ceiling_height - gap` when both are
  finite.
- The fingerprint starts with the historical terrain and surface mix. A tag slice, including
  an empty one, then mixes class byte `2`, the slice length as a little-endian `u64`, and
  each tag's three fingerprint bytes (FNV-1a). A ceiling gap is not mixed. Omitting the
  slice leaves the fingerprint unchanged.

### Hover sample, surface and outcome

`HoverSample::tag` defaults to `Ground(0)`. `HoverSample::ceiling` defaults to `None`,
which leaves the vertical step unchanged.

`HoverGround::hover_surface` defaults to the sample tag, or `Ground(0)` in free fall.
`LayeredGround` reports an `Opening` that is the highest in-reach floor triangle
(`height <= y + step_up`) even when `hover_sample` is `None` or the support under the
craft is terrain.

`HoverOutcome::surface` is that tag sampled at the start of the tick, before the position
update.

Ceiling clamp, applied after the horizontal bounds clamp and again after the floor snap,
both on the velocity from before the later clean-up copy:

- `None`, a non-finite limit, or `pos.y <= limit`: no write.
- Otherwise `pos.y = limit`, and `v.y = 0` when `v.y > 0`.

The comparison is `>`, so a craft already on the limit is left alone. The integrator
captures the ceiling once at tick start and reuses that limit.

Rise on a body floor is the body's centre-of-mass linear Y from `floor_motion`. Terrain and
static triangles contribute rise `0`.

## Agent method: `detsim.hover_layered`

Stateless read-only probe. `kind` selects a built-in scene. The call always runs Strict and
Fast and returns both hashes. `mode` selects which pose is returned (default `strict`).

| `kind` | Scene |
|---|---|
| `ramp` | Sloped triangles, height `2 + 0.5 * x`, over flat terrain at 0. Start `(0, 3, 1)`. |
| `tunnel` | Downward ceiling at y = 4, gap 0.5 m, so the origin limit is 3.5. Flat terrain at 0. A jump runs on the first tick only (`accel_jump` 8, and `jump_impulse` 15 for the axis-spring law). Start `(0, 1, 1)`. `max_y` is the highest origin Y during the run. |
| `platform` | Kinematic cuboid, half extents `(3, 0.25, 3)`, centre y = 1.75 (top at 2), linear velocity `(0, 2, 0)` m/s. The body is moved after each hover tick. Start `(0, 3, 0)`. `rise` is 2. |
| `tags` | Three probes. Ground id 4 and hazard id 7 share a deck at y = 2 over terrain at 0, start `(0, 3, 1)`. An opening deck at y = 5 over terrain that reports no height starts at `(0, 6, 1)` and is not a support. The top-level pose and tag are the hazard probe. |

```json
{
  "method": "detsim.hover_layered",
  "params": { "kind": "tunnel", "steps": 40, "mode": "strict" }
}
```

### Parameters

| Parameter | Type | Required | Description |
|---|---|---|---|
| `kind` | string | yes | `ramp`, `tunnel`, `platform` or `tags`. |
| `steps` | integer | no | Fixed ticks, `1..=240` (default 60). |
| `mode` | string | no | `strict` (default) or `fast`. |
| `dt` | number | no | Tick length in seconds, `(0, 0.1]` (default `1/60`). Sets `tick_hz` to `1/dt`. |
| `law` | string | no | `axis_spring` (default) or `vector_thrust` (`HoverRules::VectorThrustLaw` with `VectorHoverParams::default()` and `alpha_track` 8). The second law refuses a non-default `zero_tie` or `non_finite`. |
| `zero_tie` | string | no | `positive` (default) or `second_operand`: `HoverPolicy::zero_tie`. |
| `class_range` | string | no | `non_negative` (default) or `any_finite`: `HoverPolicy::class_range`. |
| `non_finite` | string | no | `recover` (default) or `pass_through`: `HoverPolicy::non_finite`. |
| `class` | object | no | Overrides of `veloc_forward`, `veloc_reverse`, `veloc_strafe`, `accel_thrust`, `accel_brake` and `accel_jump`. A negative number needs `class_range: "any_finite"`. `tunnel` uses `accel_jump` 8 unless a nonzero value is sent. |
| `forward` | number | no | Forward input held for the whole run, `-1..=1` (default 0). |

The three policies are described in `hover-core`.

### Result

`pose` is `{x, y, z}`. `velocity` is `[vx, vy, vz]`. `tag` is `{class, kind}` for ground and
hazard (`kind` is the host id) or `{class: "opening"}`. `ceiling` is a number or `null`.
`law` and `policy` echo the settings in use. `tag`, `ceiling` and `rise` come from the first tick. `rise` is metres per second
(centre-of-mass linear Y). `max_y` is the highest origin Y in metres during the run.
`state_hash` is the hash of the pose selected by `mode`. `strict_hash` and `fast_hash` are
always both present. `probes` repeats the same fields per craft; `tags` returns ground,
hazard, then opening.

### Error codes

| Code | Meaning |
|---|---|
| `hover_bad_params` | Unknown field, missing `kind`, a `kind`, `mode`, `law` or policy outside the set, a policy the chosen law does not have, a `class` number that is unknown or negative without `any_finite`, `forward` outside `-1..=1`, or `params` that is not an object. `data.field` and `data.reason` are `unknown_field`, `missing`, `wrong_type` or `out_of_range`. |
| `hover_bad_input` | `dt` is not a finite number in `(0, 0.1]`. |
| `hover_steps_limit` | `steps` is not a whole number in `1..=240`. |

## Verification

- `cargo test -p regia_phys_core --test hover_layered_trimesh`
- `cargo test -p regia_phys_core --test hover_golden --test oracle_partner_hover_step`
- `cargo test -p regia_agent --lib det_hover::layered`
