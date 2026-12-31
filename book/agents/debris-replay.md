# Deterministic debris tick replay

`physics.debris_replay` (MCP `physics_debris_replay`) is a read-only, CPU-only probe. It evaluates
one piece against an explicit plane and reports position, velocity, tumble, landing tick,
presence, and `state_hash`. It requires no scene resources and changes no saved world state.

```json
{"method":"physics.debris_replay","params":{"origin":[0,1,0],"velocity":[0,-2,0],"gravity":[0,0,0],"age":1,"tick_hz":1,"floor_point":[0,0,0],"floor_normal":[0,1,0],"restitution":0,"rest_speed":1,"max_ticks":10,"max_impacts":4,"normal_tolerance":0.001}}
```

This returns position `[0,0,0]`, velocity `[0,0,0]`, `landed:1`, `present:true`,
`integration:"semi_implicit_euler"`, `collision:"swept"`, and `mode:"strict"`. Repeat the request
and compare the state hashes. All request fields are required; unknown fields are errors.
Vectors use meters, seconds, and world +Y up. `floor_normal` must be upward and unit length within
`normal_tolerance` in squared length. `tick_hz` must be positive; restitution and rest speed must
be nonnegative. `age <= max_ticks`; `max_impacts` bounds collisions within a tick. The
method never replays more than 65,536 ticks or resolves more than 64 impacts in a tick: a higher
`max_ticks` or `max_impacts` counts as that limit. The plane
needs no triangle budget. Limits and tolerances are caller settings, not timeouts.

Errors are `debris_invalid_input` (invalid shape, non-finite value, normal, or parameter),
`debris_overflow` (a finite input overflowed arithmetic), `debris_tick_budget`, and
`debris_collision_budget`. The Rust geometry API also returns `debris_unsupported_sweep`
when a provider cannot certify a whole segment. Errors use JSON-RPC invalid-parameters status.

## Rust API and collision semantics

`regia_phys_core::debris::replay::{tick_replay_at,tick_replay_at_mode}` returns
`Result<DebrisPiece,DebrisError>`. `DebrisParams` contains launch/spread/gravity vectors, tumble,
restitution, rest speed, tick rate, bounce/rest hooks, collision rule, and `ReplayLimits`.
`DebrisState::piece_at` and `evaluate_all` are fallible read-only queries. Hosts snapshot/hash
parameters, geometry revisions, and custom-hook identities separately from the stored burst descriptors.
Snapshot byte formats for existing pieces and bursts are unchanged.

The integrator updates velocity by gravity once per tick, then sweeps the resulting linear
segment. It projects a below-support start onto that support. Incoming collisions use the
impact primitive's normal, including on ascending slopes and interior ridges. Multiple impacts
consume the remaining tick; rest stops at the impact. A point may snap upward to a queried rest
height, but a rest query just below a rounded contact cannot drop it onto another lower deck. Tangential and outgoing contact is not a
bounce. A stationary penetration is recovered without inventing a landing event.

This is bounded **tick replay**, not a continuous-time quadratic solve. A query repeats the
steps from spawn: querying every age through a lifetime L costs O(L²). Use stepped chunk state
or cached results for incremental frame-by-frame updates; choose explicit replay budgets. The separate
`debris::ballistic::eval_closed_form` tier evaluates analytical arcs against horizontal rest
heights; its height-query approximation is not an exact curved-path terrain sweep. Rigid chunks
remain ordinary solver bodies managed by `DebrisSystem`.

`ReplayCollision::LegacyEndpoints` explicitly requests the historical chord/endpoint behavior,
including its inability to detect interior ridges, its world-Y direction gate, and its lack of
penetration recovery. It exists for old replay bits. Its zero tick rate retains the historical
one-Hz fallback. New callers use the default `Swept` rule.

## One floor API

`debris::floor::DebrisFloor` serves both debris tiers. `floor_at` selects support; `sweep` supplies
the earliest incoming segment hit and stable primitive id; `rest_floor` selects rest height.
`FloorQueryAdapter` routes support through `FloorQuery::floor_under` and resting through
`FloorQuery::rest_floor` with clearance `2 * hull_half_height`. `recovery_above` explicitly permits nearest-floor start recovery within an upward band (zero disables it).
`GroundRule::RawGrid` explicitly
bypasses layered selection for both calls. Never interpolate heights from independently selected decks.

The adapter's sweep hook must cover the same geometry and rule: bridges, lower decks, holes,
and displacement. Plain planes and two-triangle `HeightGrid`s have complete built-in sweeps.
`FlatFloor` sweeps require the horizontal `+Y` normal; use `PlaneFloor` for a coherent slope.
Sweeps outside a clamped finite lattice or using wrap/custom edge rules require a custom backend.
The triangle cap bounds delivered intersection candidates; provider traversal may also inspect
rejected cells or acceleration nodes, and custom backends must bound their own search cost.
The grid visits overlapping cells/triangles, chooses the earliest
intersection, and breaks exact ties by triangle id. Bilinear/custom grids and grids with patches
require a matching custom sweep; they return an unsupported error rather than sampling endpoints.
Height-only callbacks remain valid for the historical endpoint rule and rest-height consumers.

## Determinism and parameter rationale

Strict entry establishes round-to-nearest and gradual underflow. Fast leaves FP controls alone;
Strict/Fast bit equality applies only with the same IEEE environment, build semantics, operation
order, and deterministic callbacks. Hooks must keep that environment, return finite values and
unit normals, and avoid fused operations and platform-dependent math. Poisoned-environment tests
exercise each public replay entry separately.

Defaults are independently selected illustrative meter-scale settings: a 6 m/s upward launch
rises about 1.8 meters under 9.81 m/s², spread 4/2/4 m/s widens the fan, tumble 4 rad/s makes a
turn in about 1.6 seconds, restitution 0.4 keeps 16% of normal kinetic energy, and rest speed
0.2 m/s is a visual stopping threshold. These are not fitted material constants. Every setting
and work limit is replaceable. The odd seed-domain multiplier permutes 64-bit indices;
SplitMix constants and 24-bit float extraction are algorithm/representation constants.

The legacy golden's deliberately independent height and reflection-normal callback remains a
compatibility fixture. Physical slope tests use the coherent normal `normalize(-0.35,1,0.2)`
for height `0.5 + 0.35*x - 0.2*z`, checking reflection independently of the old hash.
