# Physics prediction with rewind

A client predicts its own physics ahead of the server and corrects the prediction when the
server's state arrives. `regia_phys_core::predict::Predictor` (ADR-14720) does this for a
Physics v2 `World`:

- **Recording.** Each `Predictor::step(world, tick, commands)` applies the tick's commands, steps
  the world, and records the tracked bodies' states, the commands and (every `checkpoint_every`
  ticks) a whole-world checkpoint. The window is `window_ticks` (default 32). Steps allocate
  nothing once the buffers are warm.
- **Reconciling.** `Predictor::reconcile(world, tick, authority)` compares an authoritative state
  (`Authority::Bodies` for a list of body states, or `Authority::Snapshot` for a whole-world
  snapshot) with the recording at `tick`:
  - every error under its threshold (position, rotation, linear and angular velocity; per-body
    overrides allowed): `Within`, nothing changes;
  - past a threshold: the nearest checkpoint at or before `tick` is restored, the stored commands
    replay up to `tick`, the authority is applied, and the world steps back to the present:
    `Resimulated { from_tick, ticks, max_error, bodies_corrected }`;
  - older than the recording (or its oldest checkpoint): `TooOld`;
  - a rewind longer than `max_resim_ticks_per_frame` (summed over the frame's reconciles): the
    error at `tick` is applied to the present state instead and the history restarts at the
    present: `BudgetExceeded`;
  - a tick after the present is an error (`future_tick`);
  - a re-simulation that fails part-way (say, a stored command naming a body the authority's
    snapshot does not have) skips what failed and still steps the world back to the present; the
    first error is returned and the recording restarts at the next `step` (ADR-14794).
- **Events during a re-simulation are not live.** Continuous-collision hits and sensor hits from
  the replayed steps are kept in `Predictor::replayed_events`, tagged with their tick, and are not
  delivered again. Contact begin/end and sleep/wake events are not recorded yet.
- **Smoothing.** `Predictor::corrections` lists each corrected body with the pose it showed before
  and the corrected pose, ready for `regia_phys_core::smoothing::CorrectionSmoother`.
- **Strict check.** With `strict_check` (on in debug builds), the replay up to `tick` must
  reproduce the recording bit for bit; a mismatch is counted in `history_mismatches` and asserts.
- **Distance-tiered prediction (opt-in, default off, ADR-16727).** Set
  `PredictionSettings::tiered.enabled = true` (or configure via `physics.prediction_tiered`, or
  from `config/net.ron` `prediction.tiered`) to cut whole-world rewind cost by island distance from
  the focus (`set_focus_position` / `set_focus_entities`):
  - **Near** (`<= near_radius_m`, default 30 m, plus any focus body's island): full rewind and
    selective re-simulation through `World::step_body_subset`, skipping narrow-phase, support
    solving, constraint solving and integration for Mid and Far islands while matching full
    `World::step` bit for bit on isolated Near islands. When no Near body exceeds threshold,
    checkpoint restore and rewind are skipped completely.
  - **Mid** (`near_radius_m < d <= mid_radius_m`, default 100 m): no rewind; the authority delta is
    carried onto the present state and handed to `CorrectionSmoother::correct_with_blend` (scaled
    by `mid_blend_scale`) to blend away visually.
  - **Far** (`> mid_radius_m`): no rewind; deterministic kinematic extrapolation from the
    authoritative state forward to the present tick (`extrapolate_body_state`, clamped to
    `max_extrapolate_ticks`, optional gravity).
  - Whole-island coherence keeps every body in a connected contact/joint island in one tier, and
    `hysteresis_m` (default 2 m) prevents boundary thrashing. `CorrectionSmoother::correct_in_parent`,
    `display_in_parent` and `interpolate_in_parent` smooth and interpolate riders in a moving
    parent body's local frame.

`regia_physics::prediction::PhysicsPrediction` is the ECS resource: it owns the predicted
`World`, the `Predictor` and a `CorrectionSmoother`, binds entities to bodies, and draws bound
entities through `display(entity)`. Only the Physics v2 backend can be predicted: asking for the
rapier backend answers `unsupported_backend`, because the rapier-backed `PhysicsWorld` has no
bit-exact save and restore. For opt-in client-side contact prediction of pushed networked props
(ADR-16963), `PhysicsPrediction` also exposes `new_strict`, `upsert_entity_body`,
`set_kinematic_target`, `step_active_subset`, `capture_checkpoint`/`restore_checkpoint` and
rate-clamped `smooth_entity_transition`/`display_for`, consumed by `regia_framework::net_body`
(see [Networked rigid bodies](net-bodies.md#pushing-props)).

## Agent methods

| Method | Kind | What it does |
|---|---|---|
| `physics.prediction_stats` | read-only (`read`) | Read the prediction counters, tiered config and the last reconcile report. |
| `physics.prediction_inject` | mutating (`play`), development builds | Fake a server disagreement: move a bound entity's body by an offset some ticks back and reconcile it. |
| `physics.prediction_tiered` | mutating (`play`) | Configure or inspect distance-tiered prediction (`enabled`, radii, hysteresis, extrapolation clamp, gravity, blend scale, focus) and list each bound entity's classified tier. |

### `physics.prediction_inject` parameters

- `entity` (integer, required): an entity bound in `PhysicsPrediction`.
- `ticks_ago` (integer, default `0`): ticks before the present, `0..=window_ticks`.
- `position_offset` (`[x, y, z]`, required): meters added to the recorded position, finite within
  ±1000.

The result is `{ report, stats }`: `report.kind` is `within`, `resimulated`, `too_old`,
`budget_exceeded` or `tiered`, with that variant's fields; `stats` is the
`physics.prediction_stats` result after the reconcile.

### `physics.prediction_tiered` parameters

All fields are optional; omitting every field classifies and returns the current configuration and
bound entity tiers without changing settings:

- `enabled` (boolean): enable or disable tiered prediction (default `false`).
- `near_radius_m` (number, `>= 0`): Near island re-simulation radius, meters.
- `mid_radius_m` (number, `>= near_radius_m`): Mid snap-and-blend radius, meters.
- `hysteresis_m` (number, `>= 0`): outward hysteresis margin at tier boundaries, meters.
- `max_extrapolate_ticks` (integer): maximum ticks Far bodies extrapolate from an authoritative state.
- `extrapolate_with_gravity` (boolean): include world gravity in Far dynamic body extrapolation.
- `mid_blend_scale` (number, `> 0`): blend duration multiplier for Mid snap-and-blend corrections.
- `focus_position` (`[x, y, z]`): explicit world-space focus point.
- `focus_entities` (`[integer, ...]`): bound entity ids whose bodies act as focus points and pin
  their islands to `near`.

The result is `{ tiered, entities: [{ entity, tier }], stats }`.

### Example calls

Enable tiered prediction, inject a 0.5 m error four ticks back, then read the counters:

```json
physics.prediction_tiered {"enabled": true, "near_radius_m": 30.0, "mid_radius_m": 100.0, "focus_position": [0.0, 0.0, 0.0]}
physics.prediction_inject {"entity": 4294967297, "ticks_ago": 4, "position_offset": [0.5, 0.0, 0.0]}
physics.prediction_stats {}
```

With the default thresholds (0.01 m) the injection re-simulates four ticks, `resims` and
`reconciles` go up by one, `resim_ticks_total` by four, and `max_error_last` reads about 0.5.

### `physics.prediction_stats` result

| Key | Meaning |
|---|---|
| `present` | The scene has a `PhysicsPrediction`; every other key is absent when `false`. |
| `backend` | `phys_core`. |
| `tick` | The predicted world's tick. |
| `bound_entities` | Entities bound to bodies. |
| `window_ticks` | The rewind window. |
| `reconciles` | Reconciles run. |
| `within` | Reconciles under every threshold. |
| `resims` | Reconciles that re-simulated. |
| `resim_ticks_total` | Steps those re-simulations ran. |
| `max_error_last` | Largest position error the last reconcile found, meters. |
| `too_old` | Authorities older than the recording. |
| `budget_exceeded` | Authorities applied to the present because the rewind was over budget. |
| `history_mismatches` | Replays that did not reproduce the recording. |
| `smoother_snaps` | Corrections too large to smooth, drawn as a snap. |
| `smoother_active` | Entities with an error still blending out. |
| `over_budget` | The smoother's snap budget is exceeded: the prediction is often wrong. |
| `tiered` | Active tiered prediction configuration (`enabled`, `near_radius_m`, `mid_radius_m`, `hysteresis_m`, `max_extrapolate_ticks`, `extrapolate_with_gravity`, `mid_blend_scale`). |
| `tiered_reconciles` | Reconciles handled with tiered prediction enabled. |
| `near_resims` | Tiered reconciles that ran a Near-only subset re-simulation. |
| `near_resim_ticks_total` | Subset rewind steps run for Near islands. |
| `skipped_whole_world_rewinds` | Tiered reconciles where only Mid/Far disagreed, skipping rewind completely. |
| `mid_snaps` | Mid-tier bodies snapped for smooth blending. |
| `far_extrapolations` | Far-tier bodies linearly extrapolated. |
| `last_near_bodies` / `last_mid_bodies` / `last_far_bodies` | Tracked bodies classified into each tier on the last classification. |
| `last_resim_constraints` | Solver constraints processed during the last rewind (whole-world or Near-only subset). |
| `last_report` | The last reconcile report, `null` before the first. |

### Errors

| Code | When |
|---|---|
| `prediction_off` | No `PhysicsPrediction` resource (or the scene runs on rapier, which cannot be predicted). |
| `prediction_bad_input` | Missing or invalid `entity`, `ticks_ago` outside the window, or a bad `position_offset`. |
| `prediction_refused` | The predictor refused; `data.reason` is `unbound_entity`, `no_recorded_state`, `unknown_body` or `future_tick`. |
| `prediction_dev_only` | `physics.prediction_inject` in a shipping build. |
