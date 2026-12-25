# Networked rigid bodies (agents)

Topic `net-bodies` (ADR-2902, ADR-16963). Crates, barrels and thrown objects in a networked game:
the server simulates them and every client shows them, with opt-in client-side contact prediction
for props pushed by the local player. Characters and vehicles have their own paths
(`net-character`, vehicles); this page is about everything else that falls, rolls and gets pushed.

## Setting it up

Add `regia_framework::net_body::NetBodyPlugin` on every process, after `NetPlugin` and
`PhysicsPlugin` (the `net` feature of `regia_framework`). Then give each body:

- `Replicated { transform: Movement, profile: Some("body".into()), .. }`;
- `ReplicatedBody` (replicated, so client copies know they are bodies). Its `shape` gives copies a
  collider when they have none (`Cuboid`, `Ball`, `Capsule`, `Cylinder`); `FromEntity` (the default)
  means a prefab brings `RigidBody` and `Collider` on every process;
- on the server, a dynamic `RigidBody` (added for you when `shape` is not `FromEntity`).

Only root bodies are supported: the stepped pose is a world pose.

## What happens

On the server, after each physics step:

- a body that moved marks its `Transform` changed (the step writes it without change detection), so
  the transform fast path sends it on the profile's 1 mm grid with a smallest-three rotation;
- its linear velocity goes to `NetVelocity`, rounded to `velocity_step` (0.01 m/s) and zero under
  `rest_speed` (0.02 m/s), so a resting copy holds instead of drifting;
- when rapier puts the body to sleep it gets `NetAsleep`. Replication keeps sending until every
  client acknowledged the final pose, then sends nothing: **a sleeping body costs zero bytes**.
- when rapier wakes it (an impact, an impulse, a character push) the marker goes and the move is sent
  in the same tick;
- `NetPriorityScale = 1 + speed × speed_priority` (capped at `max_speed_priority`, 4): a tumbling crate
  wins the bandwidth budget over a slow one. Distance comes from the `body` profile (spatial, 150 m).

On a client, a copy defaults to a **kinematic proxy**: spec 74 interpolation writes its `Transform`
(linear blend, extrapolation capped at 100 ms, a decaying recovery offset after a late state, snaps
over 5 m or on a teleport) and physics follows it. Characters stand on and walk into what the
player sees. Physics render interpolation is off for copies (`NoInterpolation`).

By default (`ReplicatedBody::predict == false`), pushed bodies stay proxies (bit-identical to the
ADR-2902 path). Opt in per prop with `ReplicatedBody::with_prediction(true)` to predict pushed
props locally on the pushing client (see [Pushing props](#pushing-props)).

`net_body_teleport(world, entity, pose)` moves a server body at once: physics teleports it and
clients snap (no in-between frames).

## Pushing props

Opt-in client-side contact prediction for pushed replicated props (spec 73 § 6.5, ADR-16963):

- **Opt-in per prop.** Set `ReplicatedBody { predict: true, .. }` (or
  `ReplicatedBody::with_shape(...).with_prediction(true)`). Props with `predict == false` never
  enter the prediction set and remain pure kinematic proxies.
- **Per-client prediction set.** On each predicted tick, opt-in props touched or pre-swept by the
  local client's own predicted character or vehicle enter the client's local prediction set, along
  with contacting opt-in neighbor props up to `depth` hops away (so pushing the bottom of a
  3-crate stack admits all three crates at default `depth == 2`).
- **Hard cap and exit.** At most `cap` props (default `16`, range `0..=256`; `0` disables globally)
  are predicted simultaneously on a client. Past `cap`, the farthest props stay or return to
  kinematic proxies and report `refused_reason: "cap_exceeded"`. After `quiet_ticks` consecutive
  quiet ticks (default `20`, range `1..=600`) with no active pusher contact and speeds below rest,
  a predicted prop leaves back to a kinematic proxy.
- **Simulation, rollback and smoothing.** In-set props simulate as dynamic bodies inside a strict
  `PhysicsPrediction` world stepped via `World::step_body_subset`; non-set proxies act as moving
  kinematic obstacles (`set_target_transform`). When an authoritative server snapshot disagrees,
  the client restores the matching checkpoint, applies the server state, replays forward with the
  recorded inputs, and blends entry, reconciliation and exit offsets through `CorrectionSmoother`
  so the drawn prop does not snap. The server retains authority. Deploy matching component
  schemas on both peers because `ReplicatedBody` now carries the opt-in bit.
- **Character pushes (ADR-17083).** The server and client use the horizontal contact direction
  and apply the impulse at the prop's center of mass. A sweep can start prediction early, but
  only contact moves the prop. The server solves all players' pushes together. Equal opposing
  pushes hold a stationary crate in place. A client predicts its own push until a snapshot
  arrives, so it can briefly show movement while another player holds the crate.

To check a correction, read `net.bodies` while pushing a crate and after releasing it. The row
should change from `proxy` to `predicted` and back. Compare `prediction_stats.rollbacks` and
`prediction_stats.replayed_ticks` before and after an unexpected server impulse. Replays include
the corrections that arrived during the replayed interval. The simulation can already agree
with the server while the displayed crate still moves toward its corrected position.

## The `body` profile

| Field | Value | Why |
|---|---|---|
| `priority` | 1.0 | between props (0.5) and players (3.0); speed scales it |
| `relevance` | spatial, 150 m, hysteresis 0.15 | bodies far away do not matter |
| `max_interval_ticks` | 15 | a moving body is sent at least four times a second |
| `position_step_m` | 0.001 | sub-millimeter jitter makes no new state |
| interpolation | linear, snap 5 m, extrapolate 100 ms | spec 74 defaults |

A settled copy is within `body_position_tolerance(profile)` (half a grid step per axis, about 0.97 mm
in all) and `BODY_ROTATION_TOLERANCE_RAD` (0.005 rad) of the server.

## `net.bodies`

| Param | Type | Meaning |
|---|---|---|
| `limit` | integer, optional | rows to return, 0..=10000 (default 64); counts always cover every body |

Returns `{ side, bodies, asleep, awake, proxies, predicted, refused, bytes_per_second, fell_asleep,
woke, moved_steps, proxies_followed, teleports, prediction_policy, prediction_stats, rows }`. Each
row: `{ entity, net_id, role, kind, asleep, position, velocity, bytes_per_second, ticks_in_set,
last_correction_m, refused_reason }`.

- `asleep`: physics sleeping on the server; on a client, a non-predicted copy held at zero velocity.
- `predicted` / `refused`: counts of actively predicted props and props refused on the latest tick
  (both `0` on the server).
- `prediction_policy`: `{ cap, depth, quiet_ticks }`.
- `prediction_stats`: `{ entries, exits, rollbacks, replayed_ticks, refusals_total, max_set_size, last_refused }`.
- Row `role`: `"authority"`, `"proxy"`, `"predicted"` (while in the client prediction set) or `"local"`.
- Row `ticks_in_set`: consecutive ticks the prop has spent in the prediction set (`0` when not predicted).
- Row `last_correction_m`: magnitude in meters of the prop's last reconciliation or entry/exit blend.
- Row `refused_reason`: `null` or one of `"opt_out"`, `"disabled"`, `"cap_exceeded"`,
  `"depth_exceeded"`, `"no_shape"`.
- `bytes_per_second`: state bytes for bodies over the last 5 s, summed over connections. Only on the
  server with the relevance pipeline (`install_net_interest`); `null` elsewhere.
- `fell_asleep`, `woke`, `moved_steps`: server counters; `proxies_followed`: copies made kinematic.

How to read it: on a quiet scene `bytes_per_second` should be 0 with `asleep == bodies` and
`predicted == 0`. A body that never sleeps (a jittering stack, `can_sleep: false`) shows in `awake`
and costs bytes every send.

## `net.set_body_prediction`

Inspects or updates the client pushed-prop prediction policy (permission `play`). Omitted fields
keep their current values.

| Param | Type | Range | Default | Meaning |
|---|---|---|---|---|
| `cap` | integer, optional | `0..=256` | `16` | maximum simultaneously predicted props per client (`0` disables) |
| `depth` | integer, optional | `0..=8` | `2` | maximum contact-graph hop depth from a locally controlled pusher |
| `quiet_ticks` | integer, optional | `1..=600` | `20` | consecutive quiet ticks before returning to a kinematic proxy |

Returns `{ before: { cap, depth, quiet_ticks }, after: { cap, depth, quiet_ticks } }`.

## Errors

| Code / Reason | When |
|---|---|
| `F0002` (`data.reason: "net_bodies_not_installed"`) | no `NetBodyPlugin` on this process |
| `F0002` (`data.reason: "limit_out_of_range"`) | `net.bodies` `limit` above 10000 (non-integer `limit` sets `data.param`) |
| `net_body_prediction_out_of_range` | `net.set_body_prediction` `cap`, `depth` or `quiet_ticks` is not an integer or is outside its allowed range |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
net.bodies {"limit": 8}
net.set_body_prediction {"cap": 16, "depth": 2, "quiet_ticks": 20}
```
