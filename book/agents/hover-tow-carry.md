# Hover tow and carry

`HoverTowCarry` (`regia_detsim::hover::host`) is a sibling of `HoverSeam` (ADR-15625). It does not
change `HoverSeam::hash_into` and it does not bump `HoverSeam` `STATE_VERSION`. An empty book
writes no hull poses. A grapple runs after `HoverSeam::step_all`: the towed hull stays a seam
controller and still collides with the world through its own collider.

The projection is a sequential, mass-weighted split of a fixed offset (Erin Catto, Box2D position
solver). Orientation is corrected first, anchors are rebuilt from those attitudes, then the anchor
error is split by inverse mass. `PinnedLibm` builds the attitude, so Strict and Fast match.
Carried cargo is not a collider. It follows the carrier pose and keeps the last pose and velocity
on detach or carrier death.

`state_hash` in the agent result is a mix of the seam hash and then the tow-book hash.
`seam_hash` and `tow_hash` are the two raw digests. Events are not part of either hash.

## Rust API

- `regia_phys_core::hover::solve_grapple_tick` projects links sorted by `(tug, target)`.
- `GrappleParams::rigid(offset, mass_limit_kg)` starts from neutral anchors, correction `1`,
  `break_distance_m` `0` (distance break off), one iteration, `tug_drives`, and yaw-only attitude.
  The host overwrites the stored rotation from the seam at attach.
- `mass_allows` accepts a target mass equal to the limit and refuses a target strictly above it.
- `regia_detsim::hover::host::HoverTowCarry::{attach_tow, detach_tow, attach_carry, detach_carry,
  kill_hull, apply, inspect}`. `apply` takes a `FloorSampler` and rewrites altitude on slots the
  grapple moved, so the next hover tick does not rebuild Y from a stale height.
- Snapshot tag `towcarry`, version 1. The event log is not saved.

A tug tows one target. A target has one tug. A hull may be a target in one link and the tug of
another. One carrier may carry several cargo rows. The agent methods below send one grapple and
one cargo.

## Agent methods

Each call builds a seam of up to 32 box hulls. `detsim.hover_tow_attach` and `detsim.hover_tow_detach`
require `play` permission and are `mutating: true` (ADR-15790); `detsim.hover_tow_state` is `read`
(`mutating: false`). Shared parameters: an unused key is ignored, an unknown key is `tow_bad_params`.

### `detsim.hover_tow_attach`

Requires `tow` or `carry` (or both), then steps `steps` ticks (default 1, range `1..=10000`).

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "detsim.hover_tow_attach",
  "params": {
    "hulls": [
      { "pos": [0, 0], "mass_kg": 1000 },
      { "pos": [0, -6], "mass_kg": 500 }
    ],
    "tow": { "tug": 0, "target": 1, "mass_limit_kg": 2000, "offset": [0, 0, -4] },
    "steps": 2
  }
}
```

### `detsim.hover_tow_detach`

Holds the links for `hold_steps` (default 1, range `0..=10000`), releases `detach_what`, then
steps `release_steps` (default 1, same range). `steps` is accepted and ignored, including a value
of the wrong type. `detach_what` is `"tow"`, `"carry"`, or `"both"` (default `"both"`). A
requested kind that is not linked is not an error when another requested kind is released. When
none of the requested kinds are linked, the code is `tow_not_linked`.

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "detsim.hover_tow_detach",
  "params": {
    "hulls": [
      { "pos": [0, 0], "mass_kg": 1000 },
      { "pos": [0, -6], "mass_kg": 500 }
    ],
    "tow": { "tug": 0, "target": 1, "mass_limit_kg": 2000, "offset": [0, 0, -4] },
    "hold_steps": 0,
    "release_steps": 0,
    "detach_what": "tow"
  }
}
```

### `detsim.hover_tow_state`

Steps `steps` ticks (default 1). When `kill_slot` is set, the hull is marked dead at `kill_at`
(default 0). `kill_at` of 0 kills before the first step. `kill_at` equal to `steps` kills after
the last step. `kill_at` above `steps` is `tow_bad_params`. `kill_at` without `kill_slot` is
ignored. A dead carrier releases its tows and cargo immediately and leaves the last pose.

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "detsim.hover_tow_state",
  "params": {
    "hulls": [{ "pos": [0, 0], "mass_kg": 1000 }],
    "steps": 1
  }
}
```

## Parameters

| Parameter | Type | Required | Description |
|---|---|---|---|
| `hulls` | array | yes | 1 to 32 hulls. |
| `steps` | integer | no | Ticks for attach and state, `1..=10000` (default 1). Detach ignores it. |
| `dt` | number | no | Tick duration in seconds, `(0, 0.1]` (default `1/60`). |
| `mode` | string | no | `"strict"` (default) or `"fast"`. |
| `floor_y` | number | no | Flat floor height in metres (default `0`). |
| `rotation_mode` | string | no | `"full_attitude"` (default) or `"yaw_only"`. |
| `tow` | object | no | One grapple. Attach needs `tow` or `carry`. |
| `carry` | object | no | One cargo pose. Attach needs `tow` or `carry`. |
| `hold_steps` | integer | no | Detach only. Ticks before release, `0..=10000` (default 1). |
| `release_steps` | integer | no | Detach only. Ticks after release, `0..=10000` (default 1). |
| `detach_what` | string | no | Detach only. `"tow"`, `"carry"`, or `"both"` (default `"both"`). |
| `kill_slot` | integer | no | State only. Slot marked dead. |
| `kill_at` | integer | no | State only, read when `kill_slot` is set. `0..=steps` (default 0). |

### `hulls` entries

Known fields: `pos`, `yaw`, `mass_kg` (default 1000, finite, in `(0, 1e8]`), `input`
(`[throttle, strafe, steer]`, default zeros), `velocity`. One hull type per hull, so masses can
differ.

`pos` of `[x, z]` calls at-rest with middle argument `floor_y`. `pos` of `[x, y, z]` stores the
middle number as that floor argument, not as world Y. The hover ride height is then added, so the
body's world Y is that floor argument plus the ride height.

### `tow` object

Required: `tug`, `target`, `mass_limit_kg`. Optional: `offset` (default `[0, 0, 0]`),
`anchor_tug`, `anchor_target`, `offset_yaw`, `offset_pitch`, `offset_roll`, `correction`
(default 1), `break_distance_m` (default 0, which disables the distance break), `iterations`
(`1..=64`, default 1), `tug_drives` (default true), `lock_attitude` (default false).

Equal mass is allowed. A target mass strictly above `mass_limit_kg` does not link.

### `carry` object

Required: `carrier`, `offset`. Optional: `yaw` (default 0), added to the carrier yaw.

## Result

`steps`, `mode`, `state_hash`, `seam_hash`, `tow_hash`, `hulls`, `links`, `cargo`, `dead`,
`events`. An event `kind` is `attach`, `detach`, or `break`. `subject` is `tow` or `cargo`.
`reason` is `mass_gate`, `distance`, `carrier_dead`, `target_dead`, or null.

## Error codes

| Code | RPC | Meaning |
|---|---|---|
| `tow_bad_params` | invalid params | Unknown field, wrong type, missing required field, or a value outside its range (`data.field`, `data.reason`). `kill_at` above `steps` uses this code. A seam construction failure uses this code too; `data.reason` may name the seam's own code, and `data.code` stays `tow_bad_params`. |
| `tow_bad_input` | invalid params | A required array is missing, or a number is not a finite f32. |
| `tow_steps_limit` | invalid params | `steps`, `hold_steps`, `release_steps`, or `tow.iterations` is not a whole number in its range (`data.field`, `data.reason` `out_of_range`). |
| `tow_mass_gate` | invalid params | Target mass is strictly above `mass_limit_kg`. `data.event` is `break` and `data.reason` is `mass_gate`. Also `data.target_mass_kg` and `data.mass_limit_kg`. |
| `tow_unknown_slot` | not found | A slot is not in the fleet, including `kill_slot`. |
| `tow_same_hull` | invalid params | `tug` and `target` are the same slot. |
| `tow_already_linked` | invalid params | That tug already tows, or that target already has a tug. |
| `tow_not_linked` | not found | Detach found none of the requested kinds. |
| `tow_dead_hull` | not found | The slot is already marked dead. |

## Verification

- `cargo test -p regia_phys_core --lib hover::tow`
- `cargo test -p regia_detsim --test hover_tow_carry --test hover_tow_carry_golden`
- `cargo test -p regia_agent --lib det_hover::tow_carry`
