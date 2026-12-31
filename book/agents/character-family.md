# Configurable deterministic character family

The existing read-only `detsim.walker_simulate` method accepts a `family` object to select
`regia_phys_core::character::walker` (ADR-15415). Omit `family` to keep the existing lockstep
walker and its exact results. The probe is stateless: it creates no entity or solver body.

```json
{"method":"detsim.walker_simulate","params":{"steps":8,"rate_hz":8,"family":{"params":{"max_speed":4.0,"acceleration":8.0,"braking":8.0,"gravity":8.0,"jump_speed":4.0},"inputs":[{"movement":[1.0,0.0]},{"movement":[1.0,0.0]},{"jump":true}]}}}
```

`steps` is 1–100000 and `rate_hz` is 1–1000 (default 60). `start` is the **feet** position
for this family, default `[0, floor_y, 0]`; `floor_y` defaults to zero. `family.inputs` has
at most 4096 commands, one per tick, followed by idle commands. Each command accepts
`movement: [x,z]`, `posture: "standing" | "crouching" | "prone"`, `size`, `jump`,
`yaw_rate`, `condition`, `turn` and `aim`. Omitted fields are idle, standing, unit size and
condition 1. Movement is world-space and yaw does not rotate the input axes, unless the option
`command: "body"` is set. Jump is a one-tick edge. `condition` multiplies every speed,
acceleration, jump and steering gain and does not depend on `size`; zero stops all control.
`turn` and `aim` are read only by the `attitude` rotation option.

`family.params` accepts the public `WalkerParams` fields. Its defaults are neutral:
no speed, gravity, jump, acceleration, floor step or floor-following distance. Standing,
crouching and prone heights are 1, 0.5 and 0.25 meters; all posture movement factors are
one. Set gameplay values explicitly. Unknown parameter and input fields are errors.
When overriding `postures`, provide all three posture records with their height, clearance,
speed_scale and acceleration_scale fields.

The rules are explicit settings:

| Field | Values |
|---|---|
| `integration` | `kick_drift_kick`, `drift_kick_drift`, `semi_implicit` |
| `split_fraction` | 0–1; default 0.5 |
| `velocity_rule` | `radial`, `per_axis`, `desired` |
| `size_rule`, `jump_size_rule` | `none`, `linear`, `square_root` |
| `slope_rule` | `none`, `normal_y`, or `{"directional":{"offset":1,"factor":0.5,"min":0,"max":2}}` |
| `boundary` | `none`, or `{"clamp":{"min":[-8,-8],"max":[8,8]}}`, or the same rectangle under `wrap` |
| `yaw_rule` | `unbounded`, `{"clamp":{"min":-2,"max":2}}`, or `wrap` with an interval |

### Opt-in rules

`params.options` (`WalkerOptions`, ADR-16930) switches single parts of the tick. Every default keeps
the behavior above bit for bit, and the options combine freely. The Rust docs of
`regia_phys_core::character::walker::options` give the exact order of operations.

| Option | Values (default first) |
|---|---|
| `gravity` | `unsupported`, `always` (the floor contact removes it and the second half kick applies it again) |
| `command` | `world`, `body` (`movement` is `[lateral, forward]` along the facing) |
| `slope_command` | `horizontal`, `project` (onto the floor plane, length not restored) |
| `acceleration` | `velocity_change`, `inverse_step` (limit the three-dimensional `(desired - v)/dt`) |
| `control_kick` | `before_drift`, `split` (spread over both half kicks) |
| `ground`, `rising`, `falling` | `null`, or `{"forward_speed","reverse_speed","lateral_speed","acceleration","braking","turn":{"gain","idle_rate","moving_rate"},"tilt":{"damping","tracking","pitch_aim","pitch_forward","roll_lateral"}}`; replaces the shared settings in that phase |
| `jump` | `set_vertical`, `{"impulse":{"normal_weight":1,"up_weight":2}}` |
| `fall_drag` | `none`, `{"vertical":{"coefficient":0.05}}`, `{"body_up":{"coefficient":0.05}}` |
| `contact` | `level`, `{"normal":{"rest_speed":0.01}}` (removes only the velocity into the floor) |
| `terrain` | `{"any_slope":false,"any_step":false,"any_snap":false}`; `true` switches that limit off |
| `rotation` | `yaw_angle`, `{"attitude":{"max_rate":8,"tilt_up_weight":2}}` (axes with yaw, pitch and roll rates) |
| `condition` | `refuse` (finite and nonnegative), `{"clamp":{"non_finite":1}}` (clamp to 0–1) |
| `non_finite_velocity` | `refuse`, `zero` |

Omitted number fields of a phase are zero, so a phase without `forward_speed` does not move. With
`rotation: attitude`, `turn` 1 asks for the full yaw rate, the body leans toward the floor normal and
`yaw_rate` is not read.

```json
{"method":"detsim.walker_simulate","params":{"steps":8,"rate_hz":8,"family":{"params":{"gravity":8.0,"options":{"gravity":"always","command":"body","control_kick":"split","contact":{"normal":{"rest_speed":0.01}},"rotation":{"attitude":{"max_rate":8.0,"tilt_up_weight":2.0}},"ground":{"forward_speed":4.0,"reverse_speed":2.0,"lateral_speed":3.0,"acceleration":8.0,"braking":8.0,"turn":{"gain":4.0,"idle_rate":2.0,"moving_rate":1.0}}}},"inputs":[{"movement":[0.0,1.0],"turn":1.0},{"movement":[0.0,1.0],"turn":1.0}]}}}
```

`family.floors` optionally replaces the flat floor with up to 64 planes described by
`[height, slope_x, slope_z]`; plane height is `(height + slope_x*x) + slope_z*z`,
rounded after every f32 operation. Equal-height ties retain the first plane. An empty
list gives free fall. `family.roof` is an optional
horizontal ceiling. `family.mode` is `strict` (default) or `fast`. The probe returns
`model: "family"`, final feet position, velocity, yaw, posture, grounded flag, floor
sample and `attitude` (`null` without the `attitude` rotation option, otherwise `right`, `up`, `front`,
`yaw_rate`, `pitch_rate` and `roll_rate`), a tick-state hash, jump count and landing count. At most 256 landing events are
listed, each with tick, speed and normal. The count remains exact.
The axes are the stored f32 state that the hash covers, without rounding for display: `up` is
`cross(front, right)`, so a level body can report `[-0.0, 1.0000001, 0.0]`. Compare them with a tolerance.

To verify a scenario, call the same request twice and expect equal `hash` and `final`,
then set `family.mode` to `fast` and expect the same hash. For a landing, set `start`
above the floor with positive gravity and expect one landing with a nonnegative speed.
A `LandingImpact` reports approach speed along the floor normal; damage belongs to the host.

Hosts call the Rust family over `FloorQuery`, so bridges and lower floors use the same
query policy as other physics consumers. `step_with_motion` accepts a `WalkerMotion`
obstacle sweep: solver bodies are obstacles, never pushable support. The plain `step`
handles floors and ceilings only; the stateless protocol probe has no solver bodies or walls.
Saved character state and parameters implement `DetState` and `StateHash`. The options are part of the
parameters and the attitude is part of the state, so both take part in snapshots and hashes; default
options and an absent attitude leave the hashes unchanged.

`CharacterStep` is the interface for a custom exact movement function. It also dispatches
the existing detsim walker and framework `LockstepWalker` while retaining their own
state/input/report types and pinned arithmetic. The trait requires saved state to implement
`DetState` and `StateHash`; the framework component includes world, jump and suit settings.
`StepTick` supplies duration, mode and
`DetMath`; custom Strict implementations follow the same deterministic math rules.

Seat helpers are host APIs: `carry_to_model` walks a case-insensitive parent hierarchy,
`seat_point` applies a local seat offset to `BasisPose`, and `upright` removes pitch and
roll from a front direction. They do not create protocol methods or world state.

Errors are stable lowercase protocol codes:

| Code | Meaning |
|---|---|
| `character_bad_dt` | Invalid duration, step count or rate |
| `character_bad_input` | Invalid tick command or size |
| `character_bad_params` | Invalid settings or probe floor/roof data |
| `character_bad_result` | Invalid query, obstacle-hook or arithmetic output |
| `character_bad_state` | Invalid feet start or saved state |

A failed core step leaves its supplied state unchanged. The agent probe is read-only and
changes no world state on success or error.

The determinism-leg suite is `character` in `tools/det-legs/suites.txt`. Its individual numerical
locks are `character_flat`, `character_sloped` and `character_layered` in the `character_golden`
test target; each runs Strict and Fast and prints a `PLATFORM LEGS:` line. `character_options` in the
target of the same name locks a scenario with every option on. The same suite also
runs the family contracts and seat differential oracles without assets, a window or a GPU.
