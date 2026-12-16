# Spec hover step

`detsim.hover_spec_step` steps `regia_detsim::hover::spec::step_spec` for a fixed number of ticks
(ADR-15575). It is a second hover family beside `detsim.hover_step`. The existing hull step is
unchanged: its parameters cannot express an engine range, a clearance-rate damper, an air-control
scale on thrust, a held jet, a normal-y slide, or a heading rotated by the small-angle Taylor sine
and cosine.

The call is stateless and read-only. An empty object `{}` steps the engine defaults once, on flat
open ground, from the origin with heading `+z`. Pass the returned `state` back in to continue bit
for bit. The same `feel`, `odf`, `motion`, `input`, `state`, `ground`, `dt` and `steps` produce the
same bits on every OS and CPU. The heading and the jet fade use the Taylor polynomials
(`DetMath::sin_cos_taylor_small`, `DetMath::exp_neg_taylor`), not the provider's sine or exponential,
so every math provider agrees.

The ground is the caller's sample for the whole call. The step does not read a heightfield. One
`ground` object is reused for every tick of the call; a host that needs a new sample each tick calls
once per tick.

## Call

```
detsim.hover_spec_step { "input": { "throttle": 1.0 }, "steps": 4 }
```

```json
{ "jsonrpc": "2.0", "id": 1, "method": "detsim.hover_spec_step", "params": { "input": { "throttle": 1.0 }, "steps": 4 } }
```

```text
regia agent call detsim.hover_spec_step --params '{"input":{"throttle":1.0},"steps":4}'
```

## Parameters

Every parameter is optional.

| Name | JSON | Meaning |
|---|---|---|
| `feel` | object | `SpecFeel` fields over `SpecFeel::REGIA`. |
| `odf` | object | `SpecOdf` fields over `SpecOdf::REGIA`, then mapped by `from_odf`. |
| `motion` | object | `SpecMotion` fields. Over `SpecMotion::REGIA`, or over the mapped definition when `odf` is set. |
| `input` | object | Stick for every tick. Missing fields are neutral. |
| `state` | object | `SpecState` from an earlier result. Default: origin, heading `+z`, jump armed. |
| `ground` | object | `SpecGround` for every tick. Default: flat open ground at height 0. |
| `dt` | number | Seconds. Default `1/60`. Must be above 0 and at most 0.1. |
| `steps` | integer | Tick count. Default 1. Whole number from 1 to 100000. |

`input` fields: `throttle`, `strafe` and `turn` in `-1..=1`, `jump`, `turbo`, `manual`, `frozen`,
`yaw_command` (rad/s, or null to use the stick) and `up` (a unit axis, default straight up).
`manual` selects the manual-driver rules: scaled thrust, shared thrust, the launch envelope, the
yaw ramp by movement, `zeta` rather than `zeta_ai`, and turbo from this input. Without `manual`,
turbo follows `state.unit_turbo`.

`feel` is the engine's own round set unless the caller replaces fields. It is not a fit to a game.
A game that already has a vehicle definition sends `odf` plus the multipliers on `feel`.

## Definition map

`from_odf` checks both objects, then:

- `ride = odf.ride * feel.rest_height`
- reverse speed, strafe speed, thrust, both yaw limits, the yaw rise, the yaw fall and the jump
  acceleration each take their matching `feel` factor (`reverse_factor`, `strafe_factor`,
  `thrust_factor`, `yaw_rate_factor`, `yaw_ramp_factor`, `yaw_damp_factor`, `jump_factor`)
- when the mapped ride is positive, brake takes `brake_factor` and the shed acceleration takes
  `shed_factor` times the definition brake (not times `brake_factor`)
- a ride of 0 or less keeps the definition brake for both brake and shed
- `drag_full`, `drag_stop`, `track_response` and the four lean fields are checked and then dropped;
  the step does not read them

A `motion` object applied after that map replaces individual products. The step then checks the
finished motion and feel again.

`SpecFeel::REGIA` uses a 5 rad/s critically damped spring, a range of three rides, air control
0.25, a slide below normal y of 0.75, gravity 9.81, universal drag 0.01 per metre and coast
5 m/s². `SpecOdf::REGIA` is 30 m/s forward, 10 reverse, 15 strafe, 15 m/s² thrust, 25 m/s² brake,
10 m/s² jump, yaw 3 rad/s at rest and 1.5 at speed, and a 1 m ride. A game passes its own numbers.

The operation order (spring, air control, axes, jet, Taylor heading, semi-implicit position) is the
rustdoc on `regia_detsim::hover::spec`. Products associate left to right. `det_min`, `det_max` and
`det_clamp` replace `f32` min, max and clamp.

## Result

`{ state, report: { steps, dt }, digest }`. `state` is the `SpecState` after the last tick. `digest`
is FNV-1a over that state's debug text, so two equal bit patterns share a digest.

## Errors

| Code | When |
|---|---|
| `hover_spec_bad_params` | A `feel`, `odf` or `motion` field is unknown or outside its range. `data.field` names it (`feel.omega`, `odf.forward_speed`, `motion.ride`) and `data.reason` is `not_finite`, `negative`, `out_of_range`, `unknown_field` or `wrong_type`. |
| `hover_spec_bad_input` | `input`, `state` or `ground` has the wrong shape or a non-finite number, or `dt` is not inside `(0, 0.1]`. |
| `hover_spec_steps_limit` | `steps` is not a whole number from 1 to 100000. |

A non-finite `state` or `ground` is refused here. The Rust step, called directly, instead treats a
non-finite velocity component as 0 and returns without writing when the position or `dt` is unusable.

## Checks

`cargo test -p regia_detsim --lib hover::spec`

`cargo test -p regia_phys_core --lib taylor_hooks`

`cargo test -p regia_agent --lib det_hover::spec_step`
