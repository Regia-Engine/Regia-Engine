# Det hover contacts

`DetHoverPlugin` steps a hull that carries `DetHoverContact` through
`regia_detsim::hover::host::HoverSeam` (ADR-15613). Hull-to-hull pairs and hull-to-static boxes
resolve in the controller pipeline on the same tick. Hulls without the component stay on
`tick_hull`.

The seam is kept across ticks. It is rebuilt when the set of contact hulls, their shapes, or the
static boxes change. A rebuild drops queued solver push reactions. Changing flight, limits, or
input does not rebuild it.

Static boxes are `DetHoverObstacle` entities: axis-aligned, so yaw is not applied. An id at or
above `0x8000_0000`, a non-finite centre, or a half extent that is not finite and positive is
skipped. Hull entity indexes are `slot + 1` in ascending `DetHoverId` order. Obstacle entity
indexes are `0x8000_0000 | id`.

## Rust API

- `DetHoverContact::footprint(hull, half_height_m, mass_kg)` builds a box from the hull footprint.
  `DetHoverContact::from_shape` takes a full `HoverHullShape`, including a multi-part convex hull.
- `DetHoverObstacle { id, centre, half }` is one static box. `centre` is the world centre.
  `half` is `[half_x, half_y, half_z]`.
- `DetHoverContacts` publishes the last tick: `events`, `contacts_applied`, `contact_hulls`,
  `state_hash`, `error`, `skipped_obstacles`.
- `simulate_hover_contacts(parts, floor, request)` steps a slice for `request.steps` ticks and
  returns bodies in input order. `ContactSimRequest` carries `obstacles`, `world`, `dt`, `steps`,
  and `fast`.
- `HoverSeam::step_driven` applies per-slot `HoverSlotDrive` (limits, climb, jump, hop). An empty
  slot slice is the same float path as `HoverSeam::step_all`.
- `HoverContactKind` is `Obstacle`, `Push`, or `Controller`. `HoverContactEvent` carries seam
  entity indexes.

`DetHoverStats` gains `contact_hulls` and `contact_events` for the last tick. `HoverSeamReport`
gains `hops` and `jumps` for that tick.

## Agent methods

All three are read-only. `detsim.hover_contact_step` and `detsim.hover_contact_assert` are
stateless. `detsim.hover_contact_inspect` reads the live resource when `hulls` is omitted, and
steps a stateless scene when `hulls` is present. On the live read the scene fields are unused,
but `steps`, `dt`, `floor_y`, `mode` and `obstacles` are still checked, so an out-of-range or
wrong-typed one is refused.

A scene holds up to 32 `hulls` and 64 `obstacles`. `steps` is `1..=10000` (default 1). `dt` is in
`(0, 0.1]` (default `1/60`). `floor_y` is the flat floor in metres (default 0). `mode` is
`"strict"` (default) or `"fast"`. The state hash does not include `mode`. Listed `events` are
capped at 256; `event_count` is the full count. A hull-to-hull or hull-to-static positional touch
is listed even when `normal_impulse` is 0.

Each hull object accepts `pos` (`[x, z]` or `[x, y, z]`, the floor point passed to at-rest),
optional `yaw`, `velocity` (`[vx, vy, vz]`), `input` (`[throttle, strafe, steer]`), `hop`, `jump`,
`id`, `half_height_m` (default 0.75), `mass_kg` (default 1000), and the hover hull fields
(`params`, `limits`, `flight`, `half_length`, `half_width`).

```json
{
  "method": "detsim.hover_contact_inspect",
  "params": {}
}
```

```json
{
  "method": "detsim.hover_contact_step",
  "params": {
    "hulls": [
      { "pos": [0.0, 0.0], "input": [1.0, 0.0, 0.0] },
      { "pos": [0.0, 6.0] }
    ],
    "obstacles": [{ "id": 1, "centre": [0.0, 1.0, 12.0], "half": [4.0, 2.0, 0.5] }],
    "steps": 60,
    "dt": 0.016666668,
    "floor_y": 0.0,
    "mode": "strict"
  }
}
```

```json
{
  "method": "detsim.hover_contact_assert",
  "params": {
    "hulls": [
      { "pos": [0.0, 0.0], "input": [1.0, 0.0, 0.0] },
      { "pos": [0.0, 6.0] }
    ],
    "steps": 60,
    "mode": "strict",
    "expect": {
      "min_events": 1,
      "separated": { "a": 0, "b": 1, "min_dz": 3.5 }
    }
  }
}
```

### Parameters

| Parameter | Type | Required | Methods | Description |
|---|---|---|---|---|
| `hulls` | array | step and assert | all three | Omit on inspect to read the world. Otherwise 1 to 32 hulls. |
| `obstacles` | array | no | all three | Up to 64 static boxes (`id`, `centre`, `half`). |
| `steps` | integer | no | all three | `1..=10000`. Default 1. Out of range fails a live inspect too. |
| `dt` | number | no | all three | Tick length in seconds, `(0, 0.1]`. Default `1/60`. |
| `floor_y` | number | no | all three | Flat floor height in metres. Default `0`. |
| `mode` | string | no | all three | `"strict"` (default) or `"fast"`. |
| `expect` | object | assert | assert | Checks below. At least one field is required. |

`expect` fields:

| Field | Meaning |
|---|---|
| `min_events` | `event_count` is at least this. |
| `max_events` | `event_count` is at most this. |
| `kinds` | Each name (`obstacle`, `push`, `controller`) appears at least once. |
| `hull_z_below` | `{ index, z }`: that hull's z is below `z`. Indexes are input order. |
| `hull_z_above` | `{ index, z }`: that hull's z is above `z`. |
| `separated` | `{ a, b, min_dz }`: `hull[b].z - hull[a].z >= min_dz`. |

### Error codes

| Code | Meaning |
|---|---|
| `hover_bad_params` | A hull, obstacle, mode, or `expect` field is the wrong type, missing, or out of range. `data.field` and `data.reason` name it (`missing`, `wrong_type`, `out_of_range`, `too_many`, `empty`, `bad_mass`, `bad_hull_shape`, `bad_hull_type`, `seam_error`). |
| `hover_bad_input` | `pos`, `velocity`, `input`, `hop`, `jump`, `yaw`, `id`, `dt`, or `floor_y` is not a finite value of the right shape. |
| `hover_steps_limit` | `steps` is not a whole number in `1..=10000`. |
| `hover_contact_assert` | An `expect` check failed. `data.reason`, `data.event_count`, and `data.events` (capped at 256) describe it. |

## Verification

- `cargo test -p regia_detsim --lib hover::host::seam::slot_drive_tests`
- `cargo test -p regia_framework --lib det_hover::contacts`
- `cargo test -p regia_agent --lib det_hover::contacts`
