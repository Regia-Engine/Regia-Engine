# Physics v2 Vehicles (Agents)

`regia_phys_core::vehicle` implements wheeled and tracked vehicles as Soft Step solver-substepped
constraints (ADR-14303):

- **Single wheel-and-suspension model:** Box3D's `TireJoint` solves the suspension spring (separate
  bump and rebound damping), bump stop, lean-adjusted contact radius, rolling resistance, braking,
  tire-force height, and hard friction ellipse inside every solver substep.
- **Wheel collision testers:** Jolt's ray, sphere, and rounded-cylinder collision testers run in
  ascending wheel index order over the `WheelCastQuery` seam.
- **Substepped drivetrain:** Jolt's engine, transmission (auto/manual + clutch), limited-slip
  differentials, anti-roll bars (solved as S5a soft constraint rows with no position pass), and
  continuous tracks advance inside the solver substeps.
- **Brush tire curve:** An optional parameterized brush curve (stiffness, peak, falloff, plus a
  custom deterministic curve hook) shapes force strictly inside the `TireJoint` friction ellipse;
  disabling it reproduces the unmodified friction ellipse bit for bit.
- **Determinism and snapshots:** Engine speed, gear, clutch, wheel angular speeds, suspension
  state, anti-roll impulses, and per-wheel contacts are saved in `DetState` and mixed into
  `StateHash`. `Mode::Fast` matches `Mode::Strict` at every step.

## Discovery

Read this guide through `agent.guide` with `topic: "phys-core-vehicles"`.
`agent.schema` with `method: "physics.v2_vehicle_simulate"` returns the current parameter and
heavy-call contract; the method is included in the dispatcher coverage call list.

## `physics.v2_vehicle_simulate`

Stateless read-only method (`Permission::Read`, tool `physics_v2_vehicle_simulate`) that runs
Regia's default sample wheeled car, sample tracked vehicle, or the 40-car vehicle lot headlessly
and returns summary metrics, sampled telemetry trace frames, and the final Strict `state_hash`.

### Parameters

| Parameter | Type | Required | Description |
|---|---|---|---|
| `kind` | string | yes | `"wheeled"`, `"tracked"`, or `"lot40"`. |
| `maneuver` | string | no | `wheeled`: `"launch"` (default), `"brake"`, `"slalom"`, `"handbrake"`, `"slope20"`, `"custom"`. `tracked`: `"pivot"` (default), `"slope30"`, `"kerb"`, `"custom"`. `lot40`: `"lot60s"` (default). |
| `steps` | integer | no | Number of 60 Hz steps (`1..=3600`). Defaults vary per maneuver. |
| `substeps` | integer | no | Soft Step substeps per 60 Hz tick (`1..=16`, default `4`). |
| `brush_enabled` | boolean | no | Enable the parameterized brush tire curve inside the friction ellipse (default `true`). |
| `trace_stride` | integer | no | Sample telemetry every `N` steps (`1..=60`, default `6`). |
| `inputs` | array | no | Per-step objects `{ forward, right, brake, hand_brake, left_ratio, right_ratio }` when `maneuver` is `"custom"` (at most `3600` items). |

### Example

```json
{
  "method": "physics.v2_vehicle_simulate",
  "params": { "kind": "wheeled", "maneuver": "slalom", "steps": 380, "substeps": 4, "brush_enabled": true }
}
```

### Result

Returns `{ kind, maneuver, steps, substeps, brush_enabled, state_hash, summary, trace }`.

- `state_hash`: 16-hex-digit deterministic Strict hash of the `World` and vehicle state.
- `summary`: aggregate metrics (`start_pos`, `end_pos`, `distance_m`, `peak_speed_mps`,
  `final_speed_mps`, `peak_lateral_mps`, `peak_roll_deg`, `peak_pitch_deg`, `total_yaw_deg`,
  `final_gear`, `final_rpm`; for `lot40`: `vehicles`, `flipped_count`, `worst_roll_deg`,
  `worst_min_up_y`, `wall_mean_ms`, `wall_p50_ms`, `wall_p99_ms`, `wall_max_ms`).
- `trace`: array of sampled frames (`step`, `t`, `x`, `y`, `z`, `yaw_deg`, `pitch_deg`, `roll_deg`,
  `speed_mps`, `lateral_mps`, `rpm`, `gear`, `grounded`, plus slip/saturation fields).

### Refusals

All parameter errors return `F0002` with `data.reason`:
- `bad_params`: unknown `kind`, incompatible `maneuver`, invalid `substeps`/`trace_stride`, or
  non-finite custom input.
- `steps_limit`: `steps` or `inputs.len()` exceeds `3600`.

## Material scaling, snapshots, and sampling

`WheelDef::surface_friction_reference` specifies the material friction at which its configured
lateral and rolling tire coefficients apply unchanged. The default reference is `0.6`; a surface
with zero friction provides zero tire grip. The operation order is division of the surface
coefficient by the reference, followed by multiplication by each tire coefficient. Live wheel
settings are applied on every contact update. Material changes on persistent contacts take effect
without requiring the wheel to leave the surface.

Save both the `World` and every vehicle to resume a complete scene. Wheel settings and their
containing vehicle snapshots use version 2; custom brush function hooks must be reattached after
restore. The standalone tire/alignment/motion-lock constraints also implement `DetState`.

For custom inputs, omitted fields default to zero, except `left_ratio` and `right_ratio`, which
default to one. Direction and steering/track ratios clamp to `[-1, 1]`; brake inputs clamp to
`[0, 1]`. An empty custom input list supplies neutral input; after the last supplied item, that
item repeats. `brush_enabled` applies to wheeled and lot runs; tracked runs always return false
for it. Vehicle traces sample every `trace_stride` steps, while lot traces sample every
`5 * trace_stride` steps. Each run includes its final frame. The method is heavy read-only work
and counts against `heavy_rate_limit_per_second`.

Oversized input arrays can be refused by the dispatcher before the handler runs, with the normal
`F0002` limit envelope instead of a handler `data.reason`.

Cylinder rounding preserves the configured axle width. `TireJointDef::convex_radius_fraction`
and `TireJoint::convex_radius_fraction` default to `1.0`; controllers copy the cylinder tester's
fraction into each persistent joint. Plane prediction and suspension clearance use the same support
profile. TireJoint and Wagon snapshots also use version 2 for this extended geometry layout.

The tracked controller retains the upstream per-track drive-torque approximation: it applies
the configured transmission torque separately to each track ratio. Interpret its torque setting
as a per-track drive setting; this controller does not enforce an aggregate engine-power budget.

### Dynamic-support anti-roll reactions

The anti-roll soft row includes the chassis and both supporting bodies. It applies opposite
vertical impulses at the left and right mounts, balancing the chassis torque. When both wheels
touch one platform, their Jacobians are combined before evaluating effective mass. The same
scalar impulse drives all reactions in warm start and solve. Static supports add no solver row,
so the existing static-road arithmetic is preserved.

Cylinder cast rounding is numerically clamped between 1 mm and `0.99 * radius`; a zero rounding
fraction therefore retains the small corner radius. The support rings compensate so the full
axle width is retained. Casts start `0.5 * radius` above the mount and extend 0.05 m beyond full
travel for speculative landing contacts.

The runtime regression
`cargo test -p regia_phys_core --test vehicle_regressions anti_roll_bar_reacts_against_a_free_dynamic_platform`
checks total angular momentum of the chassis and a free platform with unequal suspension travel.
It includes a disabled-bar control and requires an active bar to produce a nonzero impulse.
