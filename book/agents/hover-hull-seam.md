# Hover hull seam (`detsim.hover_hull_seam`)

`regia_detsim::hover::host::HoverSeam` runs lockstep hover hulls as
`regia_phys_core::seam::Seam` controllers (ADR-14779, ADR-15574) using real per-part convex hulls
(`CollisionModel` → `Shape::Hull` for a single convex part or `Shape::Compound` of `Shape::Hull`
children for multi-part hulls) instead of the bounding-sphere fallback. Both pipelines — the
controller contact pipeline (`collide::step_contacts`) and the solver (`World::step`) — collide
against the same per-part convex hulls.

## Rust API

### `regia_phys_core::seam`

- `collider_to_shape_with_model(shape, Option<&CollisionModel>) -> Result<Shape, SeamError>`:
  maps `ColliderShape::Hull` + `Some(model)` to `Shape::from_collision_model(model)` (`Shape::Hull`
  or `Shape::Compound`); `None` retains the bounding-sphere fallback of `collider_to_shape`.
- `hull_collider_shape(model, wall)` and `hull_shape_from_model(model)` build `ColliderShape::Hull`
  from a `CollisionModel`.
- `Seam::add_controller_with_hull(def, Option<Arc<CollisionModel>>)` and
  `Seam::create_body_with_hull(entity, def, shape, Option<Arc<CollisionModel>>)` attach real
  per-part convex hulls to controllers and solver bodies.
- `Seam::set_controller_hull`, `Seam::remove_controller`, `Seam::remove_body`,
  `Seam::controller_hull`, `Seam::body_hull`, `Seam::controller_shape`, `Seam::body_shape`,
  `Seam::controller_geometry`, `Seam::body_geometry`, and `Seam::geometries` expose live hull
  updates, lifecycle cleanup, and read-only geometry views for segment queries.
- `ControllerDriver` (`drive_controller`, `after_controller_contacts`) and
  `Seam::step_with_driver` let custom movement laws step between step 2 (push reactions) and step 3
  (controller contacts). `regia_phys_core::hover::AxisHoverSeamDriver` drives
  `HoverRules::AxisSpringLaw` controllers on the same hook.
- `Seam` `DetState` (version 2) saves and restores the deduplicated `CollisionModel` table;
  `StateHash` folds attached models under a domain tag while preserving bit-exact hashes for seams
  without attached models.

### `regia_detsim::hover::host::seam` (re-exported from `regia_detsim::hover::host`)

- `HoverHullGeometry::{Model, Box, Sphere}` with `from_model`, `from_parts`, `from_boxes`, and
  `from_fleet_hull`.
- `HoverHullShape { geometry, mass_kg, stand_in }` and `HoverRotationMode::{FullAttitude, YawOnly}`
  with deterministic `PinnedLibm` orientation `hover_state_rotation`.
- `HoverFloor` (`SamplerFloor` for 2D `FloorSampler`, `QueryFloor` for multi-level `FloorQuery` /
  `LayeredGround`).
- `HoverSeam::{new, push_hull, push_hull_with_entity, create_body, remove_body, sync_hull_to_seam,
  set_hull_model, step_all, step_all_with_hooks, step_all_on_floor_query, step_all_on_floor}` with
  full `DetState` (`STATE_TAG = *b"hovseam\0"`) and `StateHash`.

## Agent method: `detsim.hover_hull_seam`

Stateless read-only probe that constructs a `HoverSeam`, populates up to 32 hover hulls (up to 8
hull types, each supporting multi-part convex `parts` as boxes or point clouds) and up to 64 solver
bodies, steps `1..=10000` ticks on a flat floor, and returns the deterministic `state_hash`,
`event_digest`, per-hull-type `CollisionModel` fingerprints and solver shape kinds, final poses and
velocities, contact counts, and up to 256 events.

```json
{
  "method": "detsim.hover_hull_seam",
  "params": {
    "mode": "strict",
    "steps": 60,
    "hull_types": [{
      "half_length": 2.0,
      "half_width": 2.0,
      "mass_kg": 2000.0,
      "shape": {
        "parts": [
          { "name": "chassis", "center": [0.0, -0.15, 0.0], "half": [2.0, 0.35, 2.0] },
          { "name": "turret", "center": [0.0, 1.2, 0.0], "half": [0.4, 1.0, 0.5] }
        ]
      }
    }],
    "hulls": [{ "pos": [0.0, -4.0], "yaw": 0.0, "input": [1.0, 0.0, 0.0] }],
    "bodies": [{
      "entity_id": 100,
      "body_type": "dynamic",
      "pos": [0.0, 2.4, 1.0],
      "mass_kg": 60.0,
      "shape": { "sphere": { "radius": 0.2 } }
    }]
  }
}
```

### Parameters

| Parameter | Type | Required | Description |
|---|---|---|---|
| `hulls` | array | yes | 1 to 32 hover hulls (`pos`, `yaw`, `velocity`, `type`, `input`). |
| `hull_types` | array | no | Up to 8 hull types (`half_length`, `half_width`, `half_height_m`, `mass_kg`, `params`, `stand_in`, `shape` with `parts` / `box` / `sphere`). |
| `bodies` | array | no | Up to 64 solver bodies (`entity_id`, `body_type`, `pos`, `velocity`, `mass_kg`, `shape`). |
| `seam` | object | no | `SeamParams` overrides (`obstacle_mass_ratio`, `stand_in_restitution`, `stand_in_friction`, `obstacle_restitution`, `obstacle_friction`, `event_threshold`, `edge_axes`, `solver_passes`). |
| `mode` | string | no | Execution mode: `"strict"` (default) or `"fast"`. |
| `rotation_mode` | string | no | Attitude mapping into the seam: `"full_attitude"` (default) or `"yaw_only"`. |
| `floor_y` | number | no | Flat floor height in metres (default `0.0`). |
| `dt` | number | no | Fixed tick duration in seconds, `(0, 0.1]` (default `1/60`). |
| `steps` | integer | no | Fixed ticks to step, `1..=10000` (default `60`). |

### Error codes

| Code | Meaning |
|---|---|
| `hover_bad_params` | Invalid hull type, convex part, mass, stand-in, body, mode, rotation mode, or seam setting (`data.field` and `data.reason` name the issue: `bad_hull_shape`, `bad_mass`, `bad_body`, `out_of_range`, `too_many`, `unknown_field`, `wrong_type`). |
| `hover_bad_input` | Missing or malformed `hulls`, `pos`, `velocity`, `input`, `floor_y`, or `dt`. |
| `hover_steps_limit` | `steps` is not an integer in `1..=10000`. |

## Verification

- `cargo test -p regia_phys_core --test seam_hull_parts --test seam_hull_golden --test seam_acceptance --test seam_golden`
- `cargo test -p regia_detsim --test hover_hull_seam --test hover_hull_seam_golden`
- `cargo test -p regia_agent --lib det_hover::hull_seam`
