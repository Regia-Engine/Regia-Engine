# Spring bones: hair, tails and cloth strips

Secondary motion for skinned rigs: chains of joints that lag, swing and settle after the animation has posed
the body, and are pushed out of body colliders. The calls need `regia_animation::AnimationPlugin` and a rig with
a `SpringBones` component (built from a `.spring.ron` setup, see `docs/formats/spring-ron.md`).

```rust,wrap
# use regia::prelude::*;
# use regia_core::math::{Vec3, Quat};
# use regia_scene::Transform;
# let mut commands: Commands = todo!();
# let world: &mut World = todo!();
# let app: &mut App = todo!();
# use regia_animation::{SpringBoneSetup, SpringBones};
# let rig: Entity = todo!();
let setup = SpringBoneSetup::from_ron_str(&std::fs::read_to_string("fox.glb.spring.ron")?)?;
world.entity_mut(rig).insert(SpringBones::new(setup));
```

The solver runs after the animation and any ragdoll blend, before the joint transforms and the skin palette are
written. By default it writes **rotations only**: bone lengths and the first joint's position stay the animator's.
A chain with `stretch` or `root_travel` also moves joints (see [Stretch and root travel](#stretch-and-root-travel)).
It simulates in world space, so moving or
turning the rig makes a chain swing, in fixed internal steps (60 Hz by default): the result depends on how much
time passed, not on the frame rate.

## Read

`anim.spring_list` returns every rig with spring bones:

```json
{}
→ { "count": 1, "rigs": [ { "entity": 4294967310, "enabled": true, "frozen": false, "reduced": false,
      "step_hz": 60.0, "steps_last_frame": 1, "problems": [],
      "colliders": [ { "name": "head", "joint": "head" } ],
      "chains": [ { "name": "ponytail", "joints": ["tail_0", "tail_1", "tail_2"], "enabled": true,
                    "bound": true, "stiffness": 0.15, "damping": 0.1, "frequency_hz": null,
                    "damping_ratio": null, "stretch": 0.0, "root_travel": 0.0, "gravity_dir": [0, -1, 0],
                    "gravity_power": 9.81, "hit_radius": 0.02, "colliders": ["head"],
                    "joint_limits": [ { "joint": "tail_0", "cone_half_angle": 0.6, "twist_min": -0.25, "twist_max": 0.25 } ],
                    "positions": [ [0.0, 1.7, 0.0], [0.0, 1.62, -0.05], [0.0, 1.55, -0.1] ] } ] } ] }
```

`positions` are the chain joints in world space (empty before the first frame, while frozen or when the chain is
unbound). `problems` explains a chain that did not bind: a joint missing from the skeleton, a joint that is not a
child of the previous one, an unknown collider. `frozen` and `reduced` show the distance tier from
`AnimLodCamera`.

## Tune

`anim.spring_set` changes one chain live and keeps its simulation state:

```json
{ "entity": 4294967310, "chain": "ponytail", "stiffness": 0.4, "gravity_power": 4.0 }
```

Fields: `stiffness` (0..1: `1` keeps the animated pose, `0` is a free rope), `damping` (0..1), `gravity_power`
(m/s²), `gravity_dir`, `hit_radius` (metres), `enabled`, and the fields of the next two sections. Without `chain`, `enabled` switches the whole
component. Bad values return `INVALID_PARAMS` and change nothing. An entity without `SpringBones` or an unknown
`chain` is `F0003` (not found); the same goes for `anim.spring_reset`.

`anim.spring_reset` re-seeds the chains from the animated pose next frame; call it after teleporting a rig.

### Frequency and damping ratio

Instead of `stiffness` and `damping`, a chain can be described by how it swings:

```json
{ "entity": 4294967310, "chain": "antenna", "frequency_hz": 4.0, "damping_ratio": 0.2 }
```

`frequency_hz` is swings per second (> 0). `damping_ratio` is 0..100: `0` swings forever, `0.3` (the default with a
first `frequency_hz`) swings a few times, `1` settles fastest without overshoot, more creeps back. The motion is the
same at every step rate, including the reduced distance tier; a frequency above a quarter of the step rate (15 Hz at
60 Hz) acts as that quarter.

The two ways exclude each other: `stiffness` or `damping` in a call clears the frequency, and a call that mixes both
pairs is `INVALID_PARAMS`. `anim.spring_list` shows `frequency_hz: null` for a chain on `stiffness` and `damping`.

Damping acts on motion through the world, so a chain on a rig moving steadily at speed `v` trails it by
`2 × damping_ratio × v / (2π × frequency_hz)`. Under gravity a joint hangs `gravity_power / (2π × frequency_hz)²`
metres below the pose, before the bone length holds it.

### Stretch and root travel

`stretch` (0..0.9) lets each bone lengthen or shorten by that share of its length: `0.2` keeps a bone between 80 %
and 120 %. `root_travel` (metres) lets the chain's first joint lag behind its animated position when the rig speeds up,
stops or turns, by at most that distance. Both default to 0. Use them for soft parts (cheeks, bellies, pouches) and
loose gear. They need a spring: with `stiffness` 0 nothing pulls the joints back.

## Hits and landings

`anim.spring_impulse` adds a velocity (world space, m/s) to the simulated joints:

```json
{ "entity": 4294967310, "velocity": [0.0, -3.0, 0.0] }
→ { "entity": 4294967310, "joints": 2 }
```

`chain` limits it to one chain. `center` (world point) and `radius` (metres), always together, limit it to the joints
near a hit: full strength at the center, falling to zero at the radius. `joints` is how many joints it reached; it is 0
before the first frame, while the rig is frozen by distance, and for a disabled chain. The kick acts once, in the next
fixed step. Impulses that arrive before that step add up, to at most 1000 m/s per joint. In game code:

```rust,wrap
# use regia_core::math::Vec3;
# use regia_animation::SpringBones;
# fn on_hit(springs: &mut SpringBones, hit: Vec3, fall_speed: f32) {
springs.apply_impulse(None, Vec3::NEG_Y * fall_speed);              // a landing: every chain
springs.apply_impulse_at(Some("antenna"), hit, 0.4, Vec3::X * 5.0); // a hit near one chain
# }
```

## Angle limits

Per-joint cone and twist angle limits (`.spring.ron` v2, ADR-15797, ADR-15980) constrain each
named joint during the fixed Verlet step. A cone limit turns the bone and keeps its length; on a chain with `stretch`
that is the length it has at that moment, inside the band. Chains with no limits simulate bit-identically to v1.

`anim.spring_limits_get` reads the angle limits (radians) on a rig, one chain, or one `(chain, joint)`:

```json
anim.spring_limits_get { "entity": 4294967310, "chain": "ponytail", "joint": "tail_0" }
```

Omit `joint` to inspect every limited joint on `chain`, or omit both `chain` and `joint` to list every
chain on the rig. Passing `joint` without `chain` returns `INVALID_PARAMS`.

`anim.spring_limits_set` sets or clears limits on one joint without losing simulation state:

```json
anim.spring_limits_set { "entity": 4294967310, "chain": "ponytail", "joint": "tail_0", "cone_half_angle": 0.6, "twist_min": -0.25, "twist_max": 0.25 }
```

Fields: `cone_half_angle` in `0..=PI` radians (`null` clears it), `twist_min` and `twist_max` in
`-PI..=PI` radians with `twist_min <= twist_max` (`null` clears either bound), or `clear: true` to
remove every limit on that joint (cannot be combined with angle fields). Invalid ranges or
`twist_min > twist_max` return `INVALID_PARAMS` and change nothing; an unknown entity, chain, or
joint returns `F0003`.

For out-of-process authoring tools writing `.spring.ron` files and cooking them through the asset
pipeline, see [Authoring spring-bone setups](../how-to/create/spring-bones-authoring.md).

## Seek-deterministic scrubbing and render-out

When driven by a timeline (`SpringBones::evaluate_at_time`, `SpringBones::evaluate_clip_at_time`,
`SpringBones::bake_range`, `SequencePlayer` timeline scrubbing, or render-out jobs), spring state at time `t` is
a pure function of time:

- Simulation runs in fixed internal substeps (`step_hz`) in simulation time, with zero frame-delta dependence and
  deterministic slice/`BTreeMap` iteration order.
- State checkpoints are cached every `checkpoint_interval` steps (default `30`, i.e., 0.5 s at 60 Hz) per timeline
  or clip key within a hard byte ceiling (`max_cache_bytes`, default 4 MiB; configured via
  `SpringBones::set_seek_config`). When the budget is reached, older timelines evict first, then interior
  checkpoints thin uniformly across the active timeline so memory never exceeds the ceiling.
- Seeking forward or scrubbing backwards restores the nearest earlier checkpoint and resimulates only the remaining
  substeps. Playing forward to `t`, seeking directly to `t`, reverse-scrubbing back to `t`, and stepping at 30, 60
  or 144 fps produce bit-identical joint rotations and chain positions on the same platform.
- Editing chain parameters (`setup_mut`, `anim.spring_set`), swapping the skeleton, or calling `reset` /
  `anim.spring_reset` invalidates stale checkpoints automatically.

`anim.spring_bake_report` inspects the checkpoint cache and last seek statistics for one rig (`entity`) or every
rig with `SpringBones` (when `entity` is omitted):

```json
{ "entity": 4294967310 }
→ { "entity": 4294967310, "enabled": true, "step_hz": 60.0, "checkpoint_interval": 30,
    "max_cache_bytes": 4194304, "cached_bytes": 1680, "timeline_count": 1, "checkpoint_count": 5,
    "evictions": 0, "active_timeline": 1039481209348, "current_step": 75, "current_sim_time": 1.25,
    "last_restored_step": 60, "last_resim_steps": 15, "total_evaluations": 122, "cache_hits": 121,
    "cache_misses": 1, "state_digest": "8f3a1c02b9e47150" }
```

An unknown entity or an entity without `SpringBones` returns `F0003`; a non-integer `entity` returns
`INVALID_PARAMS`.

## Verify

Step a few frames, then `anim.spring_list` and check `positions` against where the hair should hang, or take a
screenshot (`seeing.screenshot`) and look. For collisions put a collider on the body bone, let the chain settle and
check that every `positions` entry is at least `radius + hit_radius` from the collider's surface. To prove
frame-rate independence, step the same time at two fixed deltas and compare `positions`. For timeline scrubbing and
render-out parity, compare `anim.spring_bake_report`'s `state_digest` after forward play, direct seek and reverse
scrub to the same timestamp, and verify `cached_bytes <= max_cache_bytes`.

## Example calls

Example calls (`regia agent call <method> '<params json>'`; entity ids come from `scene.query_entities`):

```text
anim.spring_impulse {"entity": 4294967310, "velocity": [0.0, -3.0, 0.0]}   # kick every chain, as a landing does
anim.spring_reset {"entity": 4294967310}         # re-seed the chains from the animated pose next frame
anim.spring_bake_report {"entity": 4294967310}   # inspect seek checkpoint cache, resimulation steps and state digest
```

<!-- example-calls (ADR-12468) -->
## More example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
anim.spring_list
anim.spring_limits_get { "entity": 4294967310, "chain": "ponytail" }
anim.spring_limits_set { "entity": 4294967310, "chain": "ponytail", "joint": "tail_0", "cone_half_angle": 0.6, "twist_min": -0.25, "twist_max": 0.25 }
anim.spring_bake_report {}
```
