# Interior camera

The interior chase camera is presentation. It shortens a boom under a lid, holds a mouth zone
across a junction, and keeps the eye out of rock. It is not a lockstep tick. Stage A still has its
own floor and clip copies; this profile only moves the presented eye (ADR-8336).

| Method | Permission | What it does |
|---|---|---|
| `camera.interior_state` | read | Zone, blend, boom length, and the round-trip `state`. With `dt_s`, steps that frame. With `pivot` and `desired` together, also returns the blend-shortened eye. With `feet` as well, runs the sphere sweep over the loaded cooked world. It does not move a scene camera. |

`{}` reports the defaults and does not consume the spawn cut: zone `exterior`, blend 0, boom 4.5 m,
`seed` true. A later call passes the previous `state` object back.

## Parameters

| Name | Meaning |
|---|---|
| `dt_s` | Frame duration in seconds. Absent: report `state` and do not step. Zero keeps the blend. Negative or non-finite is `interior_bad_dt`. |
| `under_lid` | The body is under a lid this frame. Default false. Used only when `dt_s` is present. |
| `near_mouth` | The body is in a mouth band this frame. Default false. Used only when `dt_s` is present. |
| `exterior_boom_m` | Open-ground boom the blend shortens, metres. Default 4.5. Negative or non-finite is `interior_bad_boom`. |
| `pivot` | Look pivot, three metres. Pass with `desired`, or pass neither. One of the pair is `interior_bad_state`. |
| `desired` | Rig eye before the shorten, three metres. Pass with `pivot`, or pass neither. |
| `state` | Previous result's `state` object. Omitted fields start from a fresh exterior profile (`seed` still true). |
| `feet` | Body feet, three metres. With `pivot`, `desired` and `dt_s`: run the sphere sweep (see below). Without `pivot` or `dt_s` it is `interior_bad_state`. |
| `exterior` | The open-ground camera's eye this frame, three metres. Only with `feet`. Default: `desired`. |

The interior boom default is 2.5 m. The blend moves by at most `dt_s / 0.5` after the spawn cut, so a
mouth takes half a second of frame time. An interior zone that loses its lid becomes a mouth and
returns to exterior only after 30 open frames. The first outdoor frame consumes the spawn cut.
`under_lid` or `near_mouth` on that first frame snaps the blend; later frames do not.

`pivot` and `desired` together also return `eye` and `look`. `look` stays at `pivot`. `eye` is the
blend shorten, with no lid cap and no wall sweep. A host that has a cooked world places the eye
with `InteriorProfile::place` (`regia_world_geom`, feature `stage_b`): a sphere march, `segment`
against walls and roofs, then `push_disc` while the sphere still touches. A pull-in follows a 0.06 s
time constant and stops at the last clear point on that span. It does not jump the eye through rock
to the clip in one frame.

## Sphere sweep (`feet`)

With `feet`, `pivot`, `desired` and `dt_s`, the call runs that same `InteriorProfile::place` over the
cooked world the agent holds: the `terrain_mesh_layers::TerrainMeshLayers` resource, which a level
load now fills from its `<map>.meshlayers` (KI-WD-023) and a host may insert itself (with its blocker
state). The body's own under-lid and mouth tests run inside `place`, so `under_lid` and `near_mouth`
are not read. An open mouth's cut is the hole test (`ground_at` is `Cut`); the mouth band has no
ramps here, so the zone enters `interior` under a lid and does not use the band. Without a cooked
world the call answers `no_world_geom` (`data.reason` and `data.code`).

`eye` and `look` are the presented pose, `eye_boom_m` is the distance between them, `covered` is
the pose's cover flag, `swept` is true and `generation` is the geometry state's generation. The
`state` object also carries the sweep's memory between frames: `boom_len_m` (the eased boom, or
null), `last_pivot` and `last_feet` (or null). Pass it back each call, as the host's profile keeps
it between frames (`InteriorProfile::sweep_memory`, `set_sweep_memory`).

## Result

`zone` is `exterior`, `mouth`, or `interior`. `blend` runs from 0 to 1. `boom_m` is the boom length
in metres. The same fields are repeated under `state`, with `open_ticks`, `covered`, `seen_inside`,
`exiting`, `gap`, `seed`, `cover_timer_s`, and `passthrough`. `eye` and `look` are present only when
`pivot` and `desired` were both passed. `swept` is false unless the call ran the sphere sweep; then
`eye_boom_m` and `generation` are present too.

## Error reasons

`data.reason` on `camera.interior_state`:

| Reason | Meaning |
|---|---|
| `interior_bad_dt` | `dt_s` is negative or not finite. |
| `interior_bad_zone` | `state.zone` is not `exterior`, `mouth`, or `interior`. |
| `interior_bad_boom` | `exterior_boom_m` or `state.boom_m` is negative or not finite, or the shaped boom is not finite. |
| `interior_bad_state` | `pivot` and `desired` were not passed together, `feet` or `exterior` came without `pivot` and `dt_s` (or `exterior` without `feet`), a `state` field is out of range, or the shaped or swept eye is not finite. |
| `no_world_geom` | `feet` asks for the sphere sweep and no cooked world geometry is loaded. |

A wrong JSON type names `param`. A field inside `state` is named `state.zone` (and the same for the
other fields), not only the inner name.

## Limits

Without `feet` the agent method does not query the world. Ceiling clamp, sphere sweep, and junction
easing run in the presentation profile, on the frame clock. Defaults are presentation tuning (`CameraInteriorParams`):
margin 0.35 m, cover 3 m, exterior boom 4.5 m, interior boom 2.5 m, mouth blend 0.5 s, sphere 0.5 m,
floor reach 12 m. A floor farther below the caller than that reach is ignored, so a chase on the
plain does not pick a tube 30 m down. The profile is not a simulation input.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
camera.interior_state
```
