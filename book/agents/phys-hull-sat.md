# Face-Only Convex-Hull SAT Solver and Hull Import (Agents)

`regia_phys_core::collide::HullSatSolver` implements `ContactSolver` for deterministic lockstep
vehicles and structures using per-part convex hulls (`CollisionModel`), oriented boxes, and spheres
(ADR-15577):

- **Broad phase:** sorted 2D horizontal cell grid (`SortedCellBroadphase`, configurable cell size
  such as `16.0` m in `HullSatParams::hover_legacy`, neutral default `8.0` m).
- **Narrow phase:** face-normals-only separating-axis test (`edge_axes = false` by default, with
  `SeparatorMemo`, `Supports`, and `OverlapMemo` caches) and exact sphere-part tests with
  configurable `sphere_face_slack`.
- **Translation sweeps:** `motion::sweep::swept_contact_with_face_slack` runs before the discrete
  solver passes so fast bodies cannot pass through thin hulls or walls within the correction budget
  (`max_push * solver_passes`).
- **Positional and impulse passes:** `solver_passes` passes (`4` in `hover_legacy`) over every
  candidate pair plus a final pass over pairs containing a fixed body, mass-shared positional push
  capped by `max_push` (`2.0` m in `hover_legacy`, `slop = 0.01` m), restitution and capped
  Coulomb friction (`restitution = 0.2`, `friction = 0.3`, `rest_speed = 1.0` m/s in
  `hover_legacy`), optional spawn-grace sharing (`HullSatMeta::graced`), and optional repeated-hit
  restitution relief (`RecentRelief`, persisted in `DetState` and `StateHash`).
- **Vertical landing classification:** `planar_direction` resolves vertical-normal contacts
  (`|n · up| > vertical_normal`) along `up` with zero friction when either body is fixed, either is
  `aloft`, or their vertical offset exceeds their horizontal separation, and otherwise separates
  horizontally; optional `HeadOnCone` deflects foot bodies cleanly off a moving craft's nose.
- **Impact damage:** parameterized `ImpactDamageParams` (`ImpactDamageCurve::None`, `Linear`, or
  `Quadratic`, with configurable reference mass via `ImpactDamageParams::hover_quadratic_with_mass`,
  `ImpactDamageCurve::eval_with_mass`, and `ImpactDamageMass::{Nominal, Striker, SelfMass, Fixed}`,
  ADR-15911) scores ram contacts (moving-vs-moving and static obstacles via
  `speed_change`), foot contacts (via closing speed), terrain wall hits, and vertical hard landings
  (respecting `hover_landing_damage`, `friendly_fire_moving`, and `min_unhurt_speed`;
  `record_ground_impact_with_mass` supplies explicit body mass).
- **Per-part hull import:** `CollisionModel::decode_with_magic`, `CollisionModel::encode_with_magic`,
  `CollisionModel::from_part_points`, and `HullRegistry::{import_canonical, import_with_magic,
  import_part_points}` import binary per-part hull models under canonical `RGCOLM01` or any
  caller-supplied 8-byte magic header without copying or mutating the payload layout.

## Discovery

Read this guide through `agent.guide` with `topic: "phys-hull-sat"`.
`agent.schema` with `method: "physics.hull_model_import"` or `method: "physics.hull_sat_step"`
returns the exact parameter schema and contract limits.

## `physics.hull_model_import`

Stateless read-only method (`Permission::Read`, tool `physics_hull_model_import`) that decodes or
builds a per-part `CollisionModel` and returns its part counts, bounds, canonical FNV-1a
fingerprint, and optional canonical `RGCOLM01` bytes.

### Parameters

| Parameter | Type | Required | Description |
|---|---|---|---|
| `bytes_hex` | string | no | Hex-encoded binary per-part hull bytes (at most 2 MiB hex). Provide exactly one of `bytes_hex` or `parts`. |
| `magic_hex` | string | no | Expected 8-byte binary header as 16 hex characters (defaults to canonical `RGCOLM01`). |
| `parts` | array | no | Array of `{ name, points: [[x, y, z], ...] }` point clouds (1..=128 parts, <= 4096 points each). Provide exactly one of `bytes_hex` or `parts`. |
| `hull_params` | object | no | Optional `{ max_vertices, tolerance, flat_thickness }` overrides when building from `parts`. |
| `encode_canonical` | boolean | no | Include canonical `RGCOLM01` bytes as `canonical_hex` (default `false`). |

### Example

```json
{
  "method": "physics.hull_model_import",
  "params": {
    "parts": [
      {
        "name": "hull",
        "points": [[-1,-1,-2],[1,-1,-2],[-1,1,-2],[1,1,-2],[-1,-1,2],[1,-1,2],[-1,1,2],[1,1,2]]
      }
    ],
    "encode_canonical": true
  }
}
```

### Result

Returns `{ ok, part_count, vertex_count, centre, radius, lo, hi, fingerprint, parts, canonical_hex? }`.

## `physics.hull_sat_step`

Stateless heavy read-only method (`Permission::Read`, tool `physics_hull_sat_step`) that steps
`HullSatSolver` in `Mode::Strict` over the supplied bodies, imported per-part hulls, static world
bounds/floor, and optional ground impacts.

### Parameters

| Parameter | Type | Required | Description |
|---|---|---|---|
| `bodies` | array | yes | 1..=128 bodies with `id`, `position`, optional `start`, `velocity`, `rotation` (`{ right, up, front }`), `shape` (`{ kind: "none"\|"sphere"\|"box"\|"hull", ... }`), `mass`, `moving`, `hull_key`, `team`, `aloft`, `slippery`, `foot`, `graced`, `single_contact`. |
| `hulls` | object | no | Optional map from `hull_key` to `{ bytes_hex, magic_hex? }` or `{ parts, hull_params? }` (up to 32 models). |
| `preset` | string | no | `"default"`, `"hover_legacy"`, `"hover_capture"`, or `"hover_observed"`. |
| `params` | object | no | Optional `HullSatParams` overrides (`cell`, `edge_axes`, `solver_passes`, `restitution`, `friction`, `keep`, `moving`, `fixed`, `rest_speed`, `slop`, `max_push`, `vertical_normal`, `min_horizontal`, `fixed_body_mass`, `collided_speed2`, `sphere_face_slack`, `sweep_enabled`, `rule`, `hover_landing_damage`, `friendly_fire_moving`, `score_floor_clamp`, `damage_mass`, `damage_mass_source`: `"nominal"`\|`"striker"`\|`"self_mass"`\|`{"fixed": mass}`). |
| `statics` | object | no | Optional `{ bounds: [x0, x1, z0, z1], floor_y }` static clamp. |
| `steps` | integer | no | Number of ticks to step (`1..=600`, default `1`). |
| `dt` | number | no | Fixed tick duration in seconds in `(0, 1]` (default `1/60`). |
| `integrate` | boolean | no | Integrate `start = position; position += velocity * dt` before each step (default `true` when `steps > 1`, `false` when `steps == 1`). |
| `ground_impacts` | array | no | Up to 128 `{ body_id, kind: "terrain_hit"\|"hard_landing", speed, min_unhurt_speed?, mass? }` events scored via `HullSatSolver::record_ground_impact` (or `record_ground_impact_with_mass` when `mass` is supplied). |
| `retention` | object | no | `{ rule: "all"\|"last_accepted", rest_speed? }` (default `"all"`). See [Contact retention](#contact-retention). |

### Example

```json
{
  "method": "physics.hull_sat_step",
  "params": {
    "preset": "hover_legacy",
    "bodies": [
      { "id": 1, "position": [0, 1, -2.5], "velocity": [0, 0, 30], "shape": { "kind": "sphere", "radius": 3.0 }, "mass": 1500, "team": 1 },
      { "id": 2, "position": [0, 1, 2.5], "velocity": [0, 0, -30], "shape": { "kind": "sphere", "radius": 3.0 }, "mass": 1500, "team": 2 }
    ],
    "steps": 1,
    "integrate": false
  }
}
```

### Result

Returns `{ steps, state_hash, bodies, contacts, dropped, damages, impacts, hull_fingerprints, stats }`.

- `state_hash`: 16-hex-digit deterministic `Mode::Strict` hash over solver parameters, solver contact
  memory, final body states, and scored damages.
- `bodies`: final `id`, `generation`, `position`, `velocity`, `moving`.
- `contacts`: sorted `ContactRecord` entries from the final tick (`a`, `b`, `normal`, `point`,
  `penetration`, `closing_speed`, `normal_impulse`).
- `dropped`: contacts of the final tick that `retention` dropped, in the same form as `contacts`.
  `closing_speed` and `normal_impulse` are what the contact would have exchanged without bounce.
- `damages`: accumulated impact damages (`body_id`, `damage`, `max_speed`, `kind`: `"ram"`,
  `"terrain_hit"`, or `"hard_landing"`).
- `impacts`: high-speed `ContactImpact` pairs (`a`, `b`, `speed2`) exceeding `collided_speed2`.
- `stats`: broad-phase, narrow-phase, hull reuse, and impact-damage counters.

## Contact retention

By default every contact of a body gets a response. A game that stores one contact per body can opt
into `ContactRetention::LastAccepted { rest_speed }` through `HullSatAllow::retention` (or
`ContactHooks::retention` for `step_contacts`):

- Pairs are visited in ascending `retention_key` order. The default key is the pair order.
- A contact is accepted when it moves at least one body and closes faster than `rest_speed`.
- A body for which `single_contact` returns true responds only to its last accepted contact. A pair
  that no longer moves either body is dropped.
- A dropped contact changes no velocity. It is listed in `HullSatSolver::dropped()` (or
  `ContactScratch::dropped()`), reaches `on_pair` with `PairOutcome::dropped()` true, and still
  scores impact damage. It leaves no timestamp for `RecentRelief`.

For any other rule, return true from `wants_candidates` and edit the list of `ContactCandidate`s in
`select_contacts`, between detection and response. `custom_response_shared` receives which of the two
bodies the response may move. `restore_held` can put a body back at a stored pose and velocity after
detection; the step then sweeps the restored bodies once more.

In `physics.hull_sat_step` set `single_contact: true` on the bodies and pass
`"retention": { "rule": "last_accepted", "rest_speed": 0.001 }`.

## Error codes

All refusals use JSON-RPC `-32602` (`INVALID_PARAMS`) with `data.reason` equal to the code and
optional `data.field`:

| Code | Meaning |
|---|---|
| `hull_model_bad_bytes` | Binary hull hex is malformed, truncated, exceeds the 2 MiB hex limit, contains non-UTF-8 part names, out-of-range edge indices, or trailing bytes. |
| `hull_model_bad_magic` | The 8-byte binary header does not match `magic_hex` (or `RGCOLM01` when omitted), or `magic_hex` is not 16 valid hex digits. |
| `hull_model_empty` | Decoded model has zero parts, or no supplied point cloud produced a valid 3D convex hull. |
| `hull_sat_bad_params` | A parameter has the wrong type, unknown preset/shape/kind/rule, non-finite number, or invalid count or range. |
| `hull_sat_steps_limit` | `steps` is outside `1..=600`. |

## Determinism and snapshots

`HullSatParams` (`RGHSTPRM` v2, with `migrate_v1_to_v2`), `ImpactDamageParams` (`RGHSDMG1` v2, with
`migrate_v1_to_v2`), `HullSatSolver` (`RGHSTSLV` v1, persisting `contact_memory`
only), and `CollideBody<HullSatMeta>` implement `StateHash` and `DetState`. Internal broad-phase,
geometry-pool, separator, and vertex-support buffers are derived scratch and never enter snapshots
or hashes. `Mode::Strict` and `Mode::Fast` produce bit-identical results across x86-64 and aarch64.
