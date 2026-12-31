# Articulated mount (`regia_phys_core::mount`)

`regia_phys_core::mount` is a deterministic two-joint articulated mount: a yaw joint and a pitch joint
chained on a parent body and driven toward an aim (ADR-14257). Use it for a turret on a vehicle, a
sensor head, a camera gimbal or a gun on a ship deck. It is pure kinematics. It owns two joint angles
and their rates, and it never adds a body, a constraint or a solver row. What the mount does to its
parent comes back as values: the reaction torque of the drive in each step's report, and
`recoil_impulse` for a shot. The game applies these to the parent.

Every rule is an enum or a hook, every constant is a field of `MountSettings`, and the step order below
is the exact math the code runs. One `DetMath` provider gives the same bits on every target, in
`Mode::Strict` and in `Mode::Fast`.

<!-- ignore-reason: regia_phys_core is not a dependency of the book snippet crate; the crate's unit tests run the same calls -->
```rust,ignore
use regia_phys_core::linalg::{Transform, Vec3};
use regia_phys_core::mount::{
    Aim, AngleLimit, AxisSettings, MountSettings, MountState, NoHooks, ParentPoses, Stabilization,
    TargetState,
};
use regia_phys_core::{Mode, PinnedLibm};

let settings = MountSettings {
    yaw: AxisSettings { max_rate: Some(1.2), max_accel: Some(4.0), inertia: 300.0, ..Default::default() },
    pitch: AxisSettings {
        limit: AngleLimit::Asymmetric { min: -0.15, max: 1.1 },
        max_rate: Some(0.8),
        ..Default::default()
    },
    stabilization: Stabilization::World,
    muzzle_offset: Vec3::new(0.0, 0.0, -3.0),
    ..Default::default()
};
settings.validate()?;
let mut state = MountState::default();
let _fp = Mode::Strict.enter_step();
let report = settings.step(
    &mut state,
    &PinnedLibm,
    &mut NoHooks,
    ParentPoses { before: hull_before, after: hull_after },
    &Aim::Point(TargetState { position: enemy, ..Default::default() }),
    1.0 / 60.0,
)?;
hull.apply_torque(report.reaction_torque); // the game's own body API
```

## Frames

The joint frame is right-handed with `+Y` up, `+X` right and `-Z` forward. At zero angles the muzzle
looks down `-Z`.

- The yaw joint turns about `+Y`. A positive yaw turns the muzzle toward `-X`, to the left.
- The pitch joint turns about `+X`. A positive pitch raises the muzzle toward `+Y`.
- `MountSettings::base` places the joint frame in the parent body's frame. A game whose axes differ
  writes its own convention there.

`JointOrder::YawThenPitch` (the default, a ground turret) makes yaw the outer joint and pitch the inner
joint. `JointOrder::PitchThenYaw` (a trunnion carrying a traversing cradle) swaps them. With `q_o` and
`q_i` the outer and inner joint rotations:

```text
local.q = q_o * q_i
local.p = q_o.rotate(inner_offset + q_i.rotate(muzzle_offset))
world   = parent ∘ base ∘ local,   a ∘ b = (a.q.rotate(b.p) + a.p, a.q * b.q)
```

`MountSettings::muzzle(math, parent, yaw, pitch)` answers that world transform. The muzzle fires along
`muzzle.q.rotate(-Z)`. `angles_of` and `direction_of` convert between a joint-frame direction and the
two angles. At the gimbal point, when the horizontal length is at most `gimbal_epsilon`, `angles_of`
keeps the outer angle. An `Aim::Point` direction whose squared length is at most `aim_degenerate_sq`
(the default is `1000 · f32::MIN_POSITIVE`; `0.0` solves every nonzero direction) keeps the stored
targets instead of being solved.

## One step

`MountSettings::step(state, math, hooks, parent, aim, dt)` runs these stages in this order. Each
joint's range comes from its `AngleLimit`. It is worked out once, at the start of the step, from the
angles the state holds then.

1. **Parent sample.** `ParentSample::BeforeStep` (the default) reads `parent.before`, the parent's pose
   before this tick's body step. `AfterStep` reads `parent.after`. The mount frame is
   `F = P ∘ base`.
2. **Stabilization.**
   - `Stabilization::Parent` (the default) leaves the angles alone, so the muzzle turns with the
     parent.
   - `Stabilization::World` carries the angles and targets over the frame's rotation change since
     the last step. The result is the continuous solution, `ψ + wrap_pi(ψ' − ψ)`, clamped to the
     range. A clamped axis's rate becomes zero and its stop flag is set.
   - A two-joint mount holds the muzzle's direction, not its roll.
3. **Aim.**
   - `Aim::Hold` keeps the stored targets.
   - `Aim::Angles { yaw, pitch }` gives raw targets in the parent frame.
   - `Aim::Point(TargetState)` takes the aim point from the `LeadRule` and solves the direction from
     the joint origin to it for raw angles.
   - Each raw angle then goes through its axis's `TargetRule` and is limited to the range.
4. **Drive.** Yaw goes first, then pitch. The error is `e = target − angle`, and the commanded rate
   comes from `Tracking`:
   - `Snap`: jump to the target and skip the caps.
   - `RateLimited` (the default): `e / dt`. With an acceleration cap `A`, the rate is limited to
     `sign(e) · min(|e|/dt, sqrt(2A|e| + h²) − h)` with `h = A·dt/2`, so the mount brakes in time
     and stops on the target without overshoot.
   - `Pd { kp, kd }`: `ω + (kp·e − kd·ω)·dt`.
   - `Hook`: `MountHooks::track`.

   After the controller, in order: the acceleration cap clamps the rate to `ω ± A·dt`, the rate cap
   clamps it to `±R`, the angle is integrated (`a + ω·dt`), and the range clamps the angle and zeroes
   the rate. Last, an `AngleWrap::Wrap` axis reduces its angle into `[−π, π)` with `wrap_pi` and moves
   the stored target by the same amount, `target' = wrap_pi(angle) + (target − angle)`, so the error
   stays continuous across `±π`. A reduced angle outside the joint range is dropped and the clamped
   angle stays: the range wins. Keep a limited `Wrap` axis's range inside `[−π, π]`, with `−π` in the
   range whenever `+π` is, and the angle never leaves the half-open interval. `wrap_pi` is exact for
   every finite angle (`1e30` and `f32::MAX` included): it reduces by whole multiples of the f32
   constant `TAU` with integer arithmetic on the angle's bits, so `wrap_pi(π) = −π` and
   `wrap_pi(x) = x` on `[−π, π)`.
5. **Escape hatch.** `MountHooks::adjust` may rewrite the whole state.
6. **Report.** `MountStepReport` holds:
   - the world `muzzle`;
   - `reaction_torque = −(I_y α_y n_y + I_p α_p n_p)`, from each axis's `inertia`, drive
     acceleration and world joint axis;
   - `yaw_accel` and `pitch_accel`;
   - `yaw_at_limit` and `pitch_at_limit`: the axis was clamped by its range in this step, in stage 2 or
     in stage 4.

Choose `ParentSample` to match where the mount runs in your tick. When the mount steps after the
bodies, use `AfterStep` with `World` stabilization and the muzzle holds its world direction exactly.
`BeforeStep` lags the parent's turn by one tick, and the unit test
`world_stabilization_before_step_sample_lags_the_after_pose_by_one_tick` pins that lag.

## Rules

| Enum | Variants (default first) |
|---|---|
| `JointOrder` | `YawThenPitch`, `PitchThenYaw` |
| `AngleLimit` | `Unlimited`, `Symmetric { half_range }`, `Asymmetric { min, max }`, `Hook` (from `MountHooks::limit_range(axis, yaw, pitch)`, for a range that depends on the other joint) |
| `AngleWrap` | `Wrap` (reduced into `[−π, π)` when the reduced angle stays inside the range; the range wins otherwise), `Accumulate` (counts whole turns, e.g. a cable-limited joint) |
| `TargetRule` | `Nearest`: the `raw + 2πk` nearest the current angle inside the range, which goes the long way round when a stop is in the way. `Direct`: `raw` clamped to the range. |
| `Tracking` | `RateLimited`, `Snap`, `Pd { kp, kd }`, `Hook` |
| `Stabilization` | `Parent`, `World` |
| `ParentSample` | `BeforeStep`, `AfterStep` |
| `LeadRule` | `Direct`, `Linear { projectile_speed, iterations }`, `Hook` (from `MountHooks::lead_aim(muzzle, target)`) |

`LeadRule::Linear` starts at `t = 0` and repeats `aim = pos + vel·t + ½·acc·t²` and
`t = |aim − muzzle| / projectile_speed` for `iterations` rounds (at most `MAX_LEAD_ITERATIONS`, 64). It
then aims at the last `aim`.

`MountSettings::validate` refuses a setting that cannot run:

- a non-finite constant;
- a negative `half_range`, or `min > max`;
- a rate or acceleration cap that is not positive;
- a negative inertia or gain;
- a projectile speed that is not positive;
- more than 64 lead iterations;
- a negative `aim_degenerate_sq`.

`base.q` is used as it is, with no renormalization, so it must be a unit quaternion; `validate` checks
only that it is finite.

## Runtime contract

`validate` checks the settings once; `step` checks what each tick hands it, and returns `Result`:

- every input must be finite: the state, both parent poses, the aim and `dt` (`dt` also `> 0`);
- a joint range must satisfy `lo ≤ hi`, each end finite or unbounded on its own side (`−∞` below,
  `+∞` above), whether it comes from a setting or from `limit_range`;
- `track` and `lead_aim` must answer a finite value, and the state after `adjust` must be finite;
- a step whose state or report would not be finite (for example a rate of `1e30 / 1e-30`) is refused.

A refused step leaves the state as it was, and `MountError::field` names the value: a settings path
such as `yaw.max_rate`, or a step input such as `aim.yaw`, `state.yaw_rate`, `parent.before`, `dt`,
`yaw.limit` or `hooks.track`. Nothing a game passes in can put a NaN or an infinity into `MountState`.

## Hooks

`MountHooks` has four methods. Each has a default, and `NoHooks` uses every default.

| Method | Called when | Default |
|---|---|---|
| `limit_range(axis, yaw, pitch) -> (lo, hi)` | at step start, for an `AngleLimit::Hook` axis | `(−∞, ∞)` |
| `track(&TrackInput) -> f32` | stage 4 with `Tracking::Hook` | `error / dt` |
| `lead_aim(muzzle, &TargetState) -> Vec3` | stage 3 with `LeadRule::Hook` | the target position |
| `adjust(&mut MountState, dt)` | stage 5, every step | nothing |

A hook must be deterministic in its inputs for a lockstep game, and its answers must be finite (a
`limit_range` answer may be unbounded on one side); otherwise the step is refused.

## State, snapshot and hash

`MountState` holds everything a later tick reads:

- `yaw`, `pitch`, `yaw_rate`, `pitch_rate`;
- `target_yaw`, `target_pitch`;
- `last_frame_q`, the mount frame's world rotation at the last step, and `frame_valid`, false before
  the first step. `Stabilization::World` reads them: a state that skips them (the first six fields
  only) resumes as if the mount had never stepped, and its first resumed tick carries nothing.

It implements `DetState` (tag `mount\0\0\0`, version 1) and `StateHash`. Restoring a snapshot and
stepping on gives the straight run's bits, which the test `restore_then_step_equals_the_straight_run`
checks. `load` refuses a non-finite field with `bad_value`.

## Agent method: `detsim.mount_step`

`detsim.mount_step` is stateless. It steps one mount for `steps` ticks on a parent with a constant
velocity and spin, toward one held aim. It answers the state, the last step's report, the parent's
final pose, the `state_hash` and, with `trace: true`, one row per tick. Each tick, the parent moves from
`before` to `after` with `p + v·dt` and `Quaternion::integrate(ω·dt)` (`normalize(q + ½(ω·dt, 0)·q)`, with
`ω` in the world frame). The parent's rotation is read at unit length each tick, so `rotation` may have
any finite scale.

A run longer than `steps` allows, or one with a trace, is split into calls: pass the answered `state`
(all eight fields) and the answered `parent` `position` and `rotation` into the next call with the same
`velocity` and `angular_velocity`, and the split run answers the bits of one continuous run.

| Param | Meaning |
|---|---|
| `settings` | `MountSettings` overlay (see the table below). Missing fields use their defaults. |
| `state` | `{ yaw, pitch, yaw_rate, pitch_rate, target_yaw, target_pitch, frame_rotation, frame_valid }`. The targets default to the angles, `frame_rotation` to `[0, 0, 0, 1]` and `frame_valid` to `false`. Pass an answered state back unchanged to continue a run. |
| `parent` | `{ position, rotation: [x, y, z, w], velocity, angular_velocity }` in the world frame. |
| `aim` | `"hold"`, `{ yaw, pitch }` in the parent frame, or `{ point, velocity?, acceleration? }` in the world frame. |
| `dt` | Tick length in seconds, in `(0, 1]` (default `1/60`). |
| `steps` | Ticks to step, `1..=100000` (default 1). |
| `provider` | `pinned_libm` (default) or `portable_trig`. |
| `mode` | `strict` (default) or `fast`. Both answer the same bits. |
| `trace` | One row `{ tick, yaw, pitch, yaw_rate, pitch_rate, forward }` per tick, at most 4096 ticks. |

| `settings` field | JSON |
|---|---|
| `order` | `yaw_then_pitch` or `pitch_then_yaw` |
| `yaw`, `pitch` | `{ limit: "unlimited" \| { half_range } \| { min, max }, max_rate, max_accel, wrap: wrap\|accumulate, target_rule: nearest\|direct, inertia }`. A `null` cap is uncapped. |
| `tracking` | `snap`, `rate_limited` or `{ kp, kd }` |
| `stabilization` | `parent` or `world` |
| `parent_sample` | `before_step` or `after_step` |
| `lead` | `"direct"` or `{ projectile_speed, iterations }` (iterations default 4) |
| `base` | `{ position, rotation }` |
| `inner_offset`, `muzzle_offset` | `[x, y, z]` |
| `gimbal_epsilon` | number |
| `aim_degenerate_sq` | number (default `1000 · f32::MIN_POSITIVE`) |

Hooks are Rust-only. A `"hook"` limit, tracking or lead is refused with `mount_bad_params`.

```json
{ "method": "detsim.mount_step", "params": {
  "settings": { "yaw": { "max_rate": 1.5 }, "pitch": { "limit": { "min": -0.2, "max": 1.0 } },
                "stabilization": "world" },
  "parent": { "angular_velocity": [0.0, 0.5, 0.0] },
  "aim": { "point": [20.0, 5.0, -40.0] },
  "steps": 120 } }
```

The result has this shape:

```text
{ state, report: { muzzle: { position, rotation, forward }, reaction_torque, yaw_accel, pitch_accel,
  yaw_at_limit, pitch_at_limit }, parent: { position, rotation, forward }, state_hash, steps, dt,
  provider, mode, trace? }
```

| Error | When |
|---|---|
| `mount_bad_params` | A field is unknown, missing, of the wrong shape or not a finite number, a setting fails `MountSettings::validate`, or the step refused its input or overflowed (the runtime contract above). `data.field` names it: `settings.yaw.max_rate`, `aim.yaw`, `state.yaw_rate`, `dt` or `parent.rotation`. |
| `mount_steps_limit` | `steps` is not from 1 to 100000, or `trace` is on for more than 4096 ticks. |

## Tests

- `cargo test -p regia_phys_core --lib mount` runs the unit tests: limits, rate and acceleration caps,
  every controller, stabilization on a moving parent with both parent samples, lead, hooks, reaction
  torque, recoil, validation, the exact turn reduction (`wrap_pi_reduces_every_finite_angle_exactly`),
  the runtime contract, restore-then-step and the state hash.
- `cargo test -p regia_phys_core --test mount_golden` runs the determinism golden. A 600-tick scenario
  per joint order and provider (`mount_golden_pinned_libm_is_locked_and_strict_equals_fast`,
  `mount_golden_portable_trig_is_locked_and_strict_equals_fast`) records every tick's state bytes and
  report bits: a run in Strict and one in Fast must agree tick by tick, and the word each run folds its
  ticks into must equal the locked word. Each run prints a `regia-mount-golden` line for platform legs
  to compare.
- `cargo test -p regia_agent_sim --lib det_mount` runs the agent method's tests.
