# Physics v2: character controller (`regia_phys_core::character`)

A capsule character that walks, climbs steps, slides down steep slopes, drops off ledges, sticks to the floor
going down ramps and stairs, rides moving platforms and walks on multi-level floors. It moves through the
swept collide-and-slide mover (`regia_phys_core::motion::SweptSlide`), so it never ends inside static
geometry. ADR-14777; spec 142 § 6.2.

## The family

`CharacterStep<W>` is the trait every character model implements: `Params`, `State`, `Input`, `Report` and
`step(&mut self, params, world, state, input, dt)`.

- `CapsuleStep` is the default member, over a `CharacterWorld`.
- `regia_world_geom::grid_foot::GridFootStep` is the stamped-grid on-foot compat member, over a
  `GridFootWorld` (see [Choosing a character step variant](character-step-variants.md)).
- `regia_detsim::walker::WalkerStep` is the deterministic walker as a member, over a `WalkerWorld { physics,
  mover }`. It calls the walker's own step, so its goldens do not change.

## Stepping a capsule

```text
use regia_phys_core::character::{CapsuleParams, CapsuleState, CapsuleStep, CharacterInput, CharacterStep, CharacterWorld};

let params = CapsuleParams::REGIA;
let mut step = CapsuleStep::new();
let mut state = CapsuleState::at(spawn);
let world = CharacterWorld::mover(&set.scan_world()); // or a TreeMoverWorld; .with_floor(&floors)
let input = CharacterInput { wish: Vec3::new(3.0, 0.0, 0.0), ..Default::default() };
let report = step.step(&params, &world, &mut state, &input, 1.0 / 60.0);
```

Keep one `CapsuleStep` per thread and reuse it: it holds the mover's scratch buffers, so after the first few
ticks a step allocates nothing.

## Parameters and rules

`CapsuleParams::REGIA`: radius 0.3 m, half height 0.6 m, walkable normal y 0.5 (60 degrees), step up and step
down 0.3 m, step-up retry 0.15 m (`step_forward_retry`: a slow walk that lands on a stair's edge is tried again
that far past the riser, so it stands on the tread), ground probe 0.02 m, ground acceleration 40 m/s², air share 0.3, gravity -9.81 m/s² on y, mass
80 kg, no jetpack, platforms carry.

| Setting | Choices |
|---|---|
| `step_rule` | `UpForwardDown` (step up only against a wall ahead), `Off`, `Hook(StepHook)` |
| `air` | `Share(f32)` (fraction of the ground acceleration in the air), `Hook(AirHook)` |
| `jetpack` | `None`, or `Some(Jetpack { accel, max_climb, airless })` |
| `CharacterWorld::airless` | `true` in a vacuum; then `AirlessThrust::Refuse` refuses the jetpack, `Rocket` allows it |
| `platform` | `Carry` (move with an `Obstacle` body under the feet), `Ignore` |

Hop, jetpack tuning and fall damage are game rules: read `CapsuleReport::{landed, landing_speed,
left_ground, thrust_refused}` and apply an impulse through `CharacterInput::impulse`. A hook is a plain `fn`;
it is not saved, and loading params that held one is an error.

## Moving platforms

A body with `MoverRole::Obstacle` and a velocity carries the character by its start-of-tick velocity at the
contact point. The character's weight (`mass * gravity`) comes back in `CapsuleReport::platform_load` as a
force at that point for the host to apply to the body. On leaving a platform the character keeps its
velocity; on landing on one it is measured relative to it. Only linear velocity is carried.

Move the platform between ticks, then step the character in the moved world. A platform going down has
dropped `|v.y| * dt` below the feet by the next tick, which at speed is further than `ground_probe` reaches;
the step reads `CapsuleState::platform` and probes that much deeper for the same platform, so the character
rides it down instead of falling after it.

## Multi-level floors

`CharacterWorld::with_floor(&dyn FloorQuery)` adds the D3 floor query: the character keeps `state.layer`
and is clamped, lifted or snapped to the floor of its layer when the mover's ground is missing.

## Determinism and saving

`CapsuleState` and `CapsuleParams` implement `DetState` and `StateHash`; a world saved, restored and stepped
gives the same bits. The step is Strict: f32, `det_min`/`det_max`, DetMath square root, no fused multiply-add.

## Agent surface

Host-owned; no protocol method yet. A host shows a character through its own state and the `CapsuleReport`
fields. A `phys.character_*` method is owed (ADR-14777).

## Tests

- `cargo test -p regia_phys_core --test phys2_d5_character`: stairs, steep slopes, ramps, ledges, stick to
  the floor, moving platforms, air control, jetpack in a vacuum, multi-level floors, snapshots, bad input,
  a course golden, and the scan world matching the tree world.
- `cargo test --release -p regia_phys_core --test phys2_d5_character_alloc -- --nocapture`: 64 characters,
  8 re-simulated ticks, zero allocations, and the time.
- `cargo test -p regia_detsim --lib walker`: the walker as a member of the family.
