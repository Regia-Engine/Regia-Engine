# Timed mode machines (`regia_phys_core::modes`)

A mode machine gives one body a set of states, such as packed, deploying, deployed or walking, and
timed transitions between them (ADR-14258). Each state names its own collider set, mass properties,
motion type, collision filter and movement model. A transition runs for a whole number of physics
ticks. While it runs, the machine swaps collider sets at fixed ticks, blends the mass in closed form,
and switches the motion type, filter and movement model at their own ticks. The machine runs in
`Mode::Strict`, so two peers stepping the same inputs reach the same bits.

The machine never moves a body. It calls a `ModeBody` that the world implements. Collider sets go
through the world's own shape add and remove calls; a set that would sit deep inside another shape
is handled by the transition's overlap rule.

<!-- ignore-reason: regia_phys_core is not a dependency of the book snippet crate; the modes module doctest runs the same calls -->
```rust,ignore
use std::sync::Arc;
use regia_phys_core::modes::*;

let packed = StateDef::new(ColliderSetId(1), MassProps::point(100.0));
let open = StateDef::new(ColliderSetId(2), MassProps::point(120.0));
let mut def = MachineDef::new(vec![packed, open], StateId(0));
def.transitions.push(TransitionDef::new(Some(StateId(0)), StateId(1), 30)); // 30 ticks
let program = Arc::new(def.compile()?);           // checked once, shared by every body
let mut machine = ModeMachine::new(program);
machine.request(StateId(1));
// once per physics step, bodies in ascending id:
machine.pre_step(&mut body, &NoHooks, &mut events); // acts when apply_point is BeforeStep
world.step();
machine.post_step(&mut body, &NoHooks, &mut events); // acts when apply_point is AfterStep
```

## The tick, in order

Time is the machine tick (`u64`). Every duration, stage time, commit point and deferral limit is a
whole number of ticks; no wall clock and no `dt` enter a decision. One acting call:

1. adds one to the tick and asks `ModeHooks::override_step` (the escape hatch: `Run`, `Skip`, or
   `ForceSettle { state, push_out_speed }`);
2. when settled, tries the state's candidate transitions in the order `(from state id, transition
   index)`, with any-state transitions (`from: None`) last. The first one whose trigger and condition
   pass and whose collider probe accepts starts. A deferring probe stops the search for this tick;
   a refusing probe moves on to the next candidate;
3. when in a transition, runs the interruption rule for a pending request, then moves the clock one
   tick forward (or back when reversing) and applies the selections for the new elapsed tick;
4. on reaching the end (or the start, when reversing), settles: the state's own values, not a blend,
   then the events `TransitionFinished` or `Cancelled`, and `EnterState`.

At most one transition starts or settles per tick. The exact formulas (curves, lerp forms, switch
ticks) are in the module rustdoc.

## Mass and selections during a transition

Each transition names its own switch ticks and mass rule:

- `SwitchAt` is `Start`, `End` or `Tick(k)`. `motion_at`, `filter_at` and `movement_at` use it: the
  to state's value applies from that elapsed tick on.
- `mass` is a `MassBlend`. `Switch(SwitchAt)` is one switch, no blend. `Curve { curve, form }` blends
  every mass field (mass, center of mass, inertia) between the two states' values:
  - `BlendCurve` gives the weight `α`: `Step { at }`, `Linear`, `Smooth`, `Table(vec)` or `Hook(id)`.
    A table has `duration + 1` entries and every entry must be in `[0, 1]`, or `compile` refuses the
    def with `bad_alpha_table`.
  - `LerpForm` is `Weighted` (`((1 − α) · x) + (α · y)`, exactly `x` at 0 and `y` at 1) or `Delta`
    (`x + (α · (y − x))`).
  - `MassBlend::Hook(id)` asks `ModeHooks::blend_mass` for the mass at each elapsed tick.

The machine hands a hook's answer to the body unchecked. `ModeHooks::alpha` must return a weight in
`[0, 1]` and `ModeHooks::blend_mass` a mass that is finite and at least 0. Of what becomes the body's
mass, `compile` checks only a def's table and its states' masses.

## Overlap rules

When a collider swap would leave the incoming set deeper than the def's `slop` (default
`constants::LINEAR_SLOP`, 5 mm) inside another shape:

| `OverlapRule` | What happens |
|---|---|
| `Defer { max_ticks }` | The clock holds and the machine probes again next tick. After `max_ticks` deferred ticks, the swap is refused. |
| `Refuse` | Before the start, that candidate is skipped. Mid-way, the transition's `RefusedMidRule` applies (`Cancel` now, or `Reverse`). |
| `Accept { push_out_speed }` | The swap happens and the world gets `Separation::PushOut { max_speed }`. The contact solve separates the shapes no faster than that. |
| `Hook(id)` | `ModeHooks::overlap` decides, given the depth, the slop and the ticks deferred so far. |

A swap back toward the from state (a cancel, a reverse) always happens, at the transition's
`return_push_speed`, so a body can never be stuck between states.

## Interruption

A request made while a transition runs forward meets `Interrupts::early` before `commit_at`, and
`Interrupts::late` from then on:

- `Cancel` settles back at once;
- `Reverse` runs the clock back;
- `Finish` runs to the end and then takes the request;
- `Ignore` drops the request;
- `Hook` lets `ModeHooks::interrupt` pick one of the four.

A request for the to state while reversing turns the transition forward again (event `Resumed`).

## Report fields

`ModeMachine::report()` returns a serde-serializable `ModeReport`:

| Field | Meaning |
|---|---|
| `tick` | The machine tick. |
| `state` | The settled state, or the from state while in a transition. |
| `phase` | `Settled { ticks_in_state }` or `Moving { transition, to, elapsed, duration, direction }`. |
| `pending`, `pending_held` | The pending request; whether it waits for a `Finish` to end. |
| `deferred_ticks` | Ticks the current swap has been deferred. |
| `colliders`, `motion`, `filter`, `movement` | The selections handed to the body. |
| `fingerprint` | The program's hash. Two peers with different defs differ here. |
| `state_hash` | The machine state's hash, the program's fingerprint folded in. |

## Snapshots

`ModeState` implements `Snapshot` (tag `RGMODE01`, version 1) and `StateHash`. A state restored with
`ModeMachine::from_state` and stepped on matches the straight run bit for bit. `from_state` refuses a
state saved under another program.

A body created fresh, or restored without its shapes, gets every selection and the mass of where the
machine is now from `ModeMachine::sync_body`. A machine restored mid-transition hands it the blended
mass a straight run set at that tick.

## Error codes

`MachineDef::compile` and `MachineDef::validate` return a `ModeDefError`. Its `code()` is one of
`no_states`, `too_many_states`, `too_many_transitions`, `bad_initial`, `bad_slop`, `bad_mass` or
`state_mismatch`. For a bad transition, the code is the `TransitionError`'s and the message names the
transition:

| Code | Meaning |
|---|---|
| `bad_state` | `from` or `to` is not a state. |
| `self_transition` | `from` equals `to`. |
| `duration_too_long` | The duration is over `MAX_DURATION` (2^24 − 1). |
| `commit_out_of_range` | `commit_at` is past the duration. |
| `stage_out_of_range`, `stages_not_ascending` | A collider stage is not before the end, or the stages are not in strictly ascending order. |
| `switch_out_of_range` | A `SwitchAt::Tick` is past the duration. |
| `table_length`, `bad_alpha_table` | A `BlendCurve::Table` does not have `duration + 1` entries, or holds a value outside `[0, 1]`: negative, above 1, or not finite. |
| `bad_push_speed` | A push-out speed is not finite and positive. |

## Testing without a world

`RecordingBody` implements `ModeBody` by recording every call. Its overlap answers come from a table
you set with `set_depth`. The unit tests and the det-golden (`cargo test -p regia_phys_core --test
modes_golden`, Strict and Fast giving the same hash) use it.

## Not yet wired

The machine is not yet attached to physics-world bodies. Agent methods that list or drive a world's
mode machines come with that wiring; until then, `ModeReport` is what such a method returns.
