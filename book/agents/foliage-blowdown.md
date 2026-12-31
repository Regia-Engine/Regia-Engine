# External foliage forces and blowdown

External force sources feed the plant dynamics solver alongside wind, drive permanent leaning and grass flattening when bending exceeds yield limits, and fracture branches or trunks into budgeted rigid debris with break audio cues (ADR-15928).

## Force sources

Two general source types are stored in the `FoliageForceSources` ECS resource (or attached to any entity via the reflected `FoliageForceSource` component):

- **`downwash_cone`** (rotor / thruster wash): derives an effective rotor radius $R(T) = 0.14\,T^{1/3}$ (clamped to $0.15\text{–}25\text{ m}$, or overridden by `rotor_radius_m`) and actuator-disk induced velocity $v_i = \sqrt{T / (2\rho \pi R^2)}$ from `thrust_n`. Downstream wash expands linearly along `axis` with `cone_half_angle_rad`, decays with axial distance, and deflects into a radial ground-effect wall jet near `ground_y`. When `follow_entity` is set, the cone tracks the moving entity's `GlobalTransform` (and rotates `axis` when `orient_with_entity` is true).
- **`shock_front`** (expanding radial blast ring): expands outward from `position` at `front_speed_m_per_s` starting at `start_tick`. Overpressure attenuates as $(r_{\text{ref}} / r)^p$ (`reference_distance_m`, `falloff_exponent`) with a short Friedlander positive-phase pulse of length `duration_s` and shape `decay_shape`. Post-shock particle velocity and dynamic pressure follow Rankine-Hugoniot jump relations in dry air ($\gamma = 1.4$).

## Yield, flattening, felling, and fracture

- **Permanent lean and flattening:** when bending angle or basal bending stress exceeds a preset's yield threshold, rate-independent plastic return mapping accumulates permanent per-instance root lean (`root_lean_xz`), normalized flattening (`flatten` in `0..=1`), and per-bone plastic bends (`bone_plastic`) on `FoliageBlowdownState`. Herbaceous plants and grass flatten radially away from the load; `GrassTrample` also stamps radial shock rings and downwash footprints into the terrain grass clipmap.
- **Radial blowdown:** standing timber pushed past its critical root-plate overturning angle or root anchorage limit tips under gravity (`felled = true`) pointing radially away from the shock center, without requiring per-tree scripting.
- **Persistence:** `FoliageBlowdownState` is a reflected, serde-serializable ECS component written back to damaged plants so scene and demo saves preserve the aftermath. For large-scale forests (50,000+ instances), `BlowdownForest` provides sparse binary (`RFBD` v1) and RON snapshots (`BlowdownForestSnapshot`).
- **Fracture, debris budget, and audio:** stress exceeding flaw-scaled modulus of rupture snaps branches or trunks. `FoliageWeatherPlugin` gates rigid debris spawning through `DebrisBudget` (`physics.debris_budget`), emits `FoliageFractureEvent` with world position, member diameter `size_m`, mass, and `species`, and dispatches `DestructionFxMessage` (`FxKind::BondBreak`) to the existing break sound bank (`ImpactBank` / `PhysicsAudioPlugin` and `DestructionFxPlugin`), matching `species` first and falling back to `"wood"`.

## Agent methods

### `foliage.add_force_source`

- **Permission:** `play` (mutating)
- **Parameters:**
  - `kind` (`string`, required): `"downwash_cone"` or `"shock_front"`.
  - `position` (`[number, number, number]`, optional if `follow_entity` is a live entity): world origin in meters.
  - `follow_entity` (`integer`, optional): entity id whose `GlobalTransform` updates the source each tick.
  - `orient_with_entity` (`boolean`, optional): rotate a downwash cone's `axis` with `follow_entity` (default `true` when following).
  - For `downwash_cone`: `thrust_n` (`number`, required, `> 0`), `rotor_radius_m` (`number`, optional, `0` auto), `cone_half_angle_rad` (`number`, optional, default `0.24`), `axis` (`[x, y, z]`, optional, default `[0, -1, 0]`), `max_range_m` (`number`, optional, `0` auto), `ground_y` (`number`, optional, default `0`).
  - For `shock_front`: `front_speed_m_per_s` (`number`, required; `0` follows the decaying front of the blast that makes the reference overpressure), `peak_overpressure_pa` (`number`, required), `reference_distance_m` (`number`, optional, default `100`), `falloff_exponent` (`number`, optional, default `1.25`), `duration_s` (`number`, optional, default `0.8`), `decay_shape` (`number`, optional, default `1.0`), `max_radius_m` (`number`, optional, `0` auto), `start_tick` (`integer`, optional, default current foliage tick).
- **Result:** `{ id, active_count, source: { id, kind, position, follow_entity, orient_with_entity, enabled, from_component, params, derived } }`
- **Errors:** `F0002` (invalid parameter), `foliage_force_source_limit` (64 active sources already registered).

Example:

```json
{
  "method": "foliage.add_force_source",
  "params": {
    "kind": "shock_front",
    "position": [0.0, 0.0, 0.0],
    "front_speed_m_per_s": 343.0,
    "peak_overpressure_pa": 380000.0,
    "duration_s": 0.8
  }
}
```

### `foliage.remove_force_source`

- **Permission:** `play` (mutating)
- **Parameters:** `id` (`integer`, required) — source id returned by `foliage.add_force_source`.
- **Result:** `{ id, removed, active_count }`
- **Errors:** `F0002`, `F0003` (no `FoliageForceSources` resource), `foliage_unknown_force_source`.

Example:

```json
{
  "method": "foliage.remove_force_source",
  "params": {
    "id": 1
  }
}
```

### `foliage.force_sources`

- **Permission:** `read`
- **Parameters:** `{}`
- **Result:** `{ count, max_sources, tick, hz, sources: [{ id, kind, position, follow_entity, orient_with_entity, enabled, from_component, params, derived }] }`
- **Errors:** `F0003` (no `FoliageForceSources` or `FoliageDynamicsRuntime` resource).

Example:

```json
{
  "method": "foliage.force_sources",
  "params": {}
}
```

### `foliage.blowdown_state`

- **Permission:** `read`
- **Parameters:**
  - `entity` (`integer`, optional): inspect a single ECS plant entity (`foliage_not_a_plant` if not a plant).
  - `center` (`[x, z]` or `[x, y, z]`, optional) and `radius_m` (`number`, optional): horizontal spatial filter.
  - `damaged_only` (`boolean`, optional, default `false`): filter to leaned, flattened, felled, or fractured entries.
  - `limit` (`integer`, optional, `1..=512`, default `64`): cap for `plants` and `forest.instances`.
  - `events_limit` (`integer`, optional, `0..=256`, default `16`): how many of the newest tree-break events to return.
- **Result:** `{ tick, active_force_sources, plant_count, plants: [{ entity, key, species, position, current_bend_rad, lean_xz, lean_angle_rad, lean_direction_xz, flatten, felled, trunk_fractured, fracture_joints, fractured_bones, peak_stress_ratio, damaged }], forest: { instance_count, ticks, total_fractures, state_digest, summary, instances }, totals, recent_events }`. `recent_events` lists tree-break events, oldest first, with the fields of [`FoliageFractureEvent`](film-contracts.md).
- **Errors:** `F0002`, `F0003` (neither `FoliageDynamicsRuntime` nor `BlowdownForest` is present), `foliage_not_a_plant`.

Example:

```json
{
  "method": "foliage.blowdown_state",
  "params": {
    "damaged_only": true,
    "limit": 32
  }
}
```

## Error codes

| Code | Meaning | Fix |
|---|---|---|
| `F0002` | A parameter is missing, unknown, or out of range. | Check the parameter name in the error message against this page. |
| `F0003` | The app has no foliage force/blowdown resource installed. | Add `FoliageDynamicsPlugin` or call `foliage.add_force_source`. |
| `foliage_force_source_limit` | 64 active external force sources are already registered. | Remove an unused source with `foliage.remove_force_source`. |
| `foliage_unknown_force_source` | No active external force source matches `id`. | Inspect active ids with `foliage.force_sources`. |
| `foliage_not_a_plant` | The requested entity has no foliage dynamics or blowdown state. | Attach `FoliageDynamics` and `FoliagePlantModel` and step the runtime. |
