# Choosing a character step variant

Every deterministic character controller implements `regia_phys_core::character::CharacterStep<W>`.
Pick the variant with `CharacterStepVariant` (`regia_world_geom::grid_foot`); the default is
`CharacterStepVariant::Capsule`. ADR-14777, ADR-16861.

| Variant | Implementation | What it does | Use it for |
|---|---|---|---|
| `Capsule` (default) | `regia_phys_core::character::CapsuleStep` | Swept capsule on `SweptSlide` with stairs, steep-slope sliding, ledge drops, moving platforms, multi-level `FloorQuery`, air control and jetpack. | Every new character controller. |
| `GridFoot` (compat) | `regia_world_geom::grid_foot::GridFootStep` | Stamped XZ support grid (`PilotGrid` / `CookedSupportGrid`), building wall rings, rotated hull boxes, loose/fixed blocker boxes, bucketed rock spheres (`SphereBuckets`), and optional disc obstacles in fixed source order. | Hosts that require bit-identical stamped-grid footing and sphere-bucket push-out. |
| Walker (separate family) | `regia_detsim::walker::WalkerStep` | Deterministic multi-leg walker step over `WalkerWorld`. | Multi-leg walkers; shares `CharacterStep`, not the arithmetic of `CapsuleStep` or `GridFootStep`. |

## Parameters and defaults

`FootParams::REGIA` (`Default`) holds Regia's own numbers (`radius_m = 0.30`, `skin_m = 0.03`,
`step_up_m = 0.30`, `step_down_m = 0.30`, `cell_m = 0.50`, `push_cap_m = 0.40`, `bucket_m = 12.0`,
`airless_thrust = AirlessThrust::Refuse`). `FootParams::compat_fixture()` holds the compat
contract values (`radius_m = 0.35`, `skin_m = 0.04`, `step_up_m = 0.55`, `step_down_m = 0.55`,
`cell_m = 0.75`, `push_cap_m = 0.50`, `bucket_m = 16.0`, `airless_thrust = AirlessThrust::Rocket`).

Air control and jetpack thrust are game rules behind `GridFootAirHook`, respecting
`FootParams::airless_thrust` and `GridFootWorld::airless`.

## Stepping `GridFootStep`

```text
use regia_phys_core::character::CharacterStep;
use regia_world_geom::compat::onfoot::PilotGrid;
use regia_world_geom::grid_foot::{
    FootParams, GridFootInput, GridFootState, GridFootStep, GridFootWorld,
};

let params = FootParams::REGIA;
let mut step = GridFootStep::new();
let mut state = GridFootState::at([0.0, 0.0, 0.0]);
let grid = PilotGrid::default();
let world = GridFootWorld::grid_only(&grid);
let input = GridFootInput {
    delta_xz: [0.25, 0.0],
    stick_floor: true,
    thrust: false,
};
let report = step.step(&params, &world, &mut state, &input, 1.0 / 60.0);
```

Reuse one `GridFootStep` per thread so its scratch buffers allocate nothing once warm.

### Operation order

1. Skip if `dt` is non-finite or `<= 0`.
2. Run `GridFootAirHook` if installed (or report `thrust_refused` in vacuum under `AirlessThrust::Refuse`).
3. If `world.discs` is non-empty, push clear of obstacle hull/wreck discs via `DiscPushSolver`.
4. Horizontal resolution:
   - With `delta_xz == [0.0, 0.0]`: buildings (local grid slide or door-notched wall ring),
     rotated hull boxes (`push_out_of_hull_box_with_skin`), world grid and loose/fixed boxes
     (`slide_move_with`), sphere buckets (`SphereBuckets::push_out`), then cancel inward
     horizontal velocity when pushed by more than `1e-3` m.
   - With non-zero `delta_xz`: sweep world grid and boxes first, then buildings, hull boxes,
     post-push settle, sphere buckets and velocity projection.
5. If `stick_floor && !state.airborne`, clamp vertical position to reachable ground/grid/box
   supports within `[-step_down_m, +step_up_m]`.

`GridFootStep::floor_y` evaluates support floors in order: world support grid, `SupportShapes`
hook, building grids, loose boxes (skipping `force_block`) and fixed boxes.

## Cooked support grid and free-spot query

- `regia_world_geom::support_grid::cook_support_grid` cooks raw triangles, floor rectangles, wall
  boxes and door mouths into a `CookedSupportGrid` (`RGSG` v1 canonical bytes, BLAKE3
  `content_hash`, `DetState`, `StateHash`). Building rosters stay in the host game.
- `regia_phys_core::query::free_spot::{free_spot, free_spot_oriented, free_spot_or_fallback}`
  searches a caller-supplied offset slice for the first spot clearing non-excluded, `PairFilter`-passing
  occupants while remaining on the same floor (`NoFloorConstraint`, `LayeredFreeSpotFloor`, or
  `regia_world_geom::grid_foot::CompatGalleryFloor`).

## Agent surface

Character step variants are host-owned and add no new protocol method. Hosts report their
`CharacterStepVariant`, `GridFootState` and `GridFootReport` fields through their own state.

## Tests

- `cargo test -p regia_world_geom --test compat_contract grid_foot`: contract C12
  (`grid_foot_matches_oracle` over 100,000 seeded steps, `foot_*`, `sphere_buckets_*`,
  `foot_character_is_stopped_by_hull_wreck_and_set_piece`).
- `cargo test -p regia_world_geom --test grid_foot_step`: shared `CharacterStep` trait with
  `CapsuleStep`, `CharacterStepVariant`, `CookedSupportGrid` cook/codec, `PairFilter`,
  `SupportShapes`, `AirlessThrust` hook and `CompatGalleryFloor`.
- `cargo test -p regia_phys_core --test free_spot`: standalone `query::free_spot` tests.
