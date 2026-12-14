# Movement models

Regia has two kinds of movement code, and a game picks per model which one it uses (ADR-8841):

- **Lockstep models** in `regia_detsim` (and the collision queries of `regia_world_geom`): pure steps that give
  the same bits on every CPU architecture, checked by `cargo xtask det-scan` and pinned by determinism goldens.
- **Physical models** in `regia_physics` (rapier): rigid bodies, joints, tires, ragdolls. They give the same bits
  on the same build and the same CPU architecture, which is what a server, a replay or single-player needs.

A lockstep game runs its simulation on every machine from inputs only, so every model on that simulation must be
a lockstep model. A server-authoritative or single-player game may use either kind.

## The rule for lockstep games

- The simulation reads only the steps and queries of the lockstep closure (`docs/ci/lockstep-closure.toml`):
  `regia_detsim`, `regia_world_geom`, `regia_nav::det`, `regia_rules` and `regia_net::lockstep`, plus the game's
  own code under the same scan.
- Physics output never feeds back. The simulation reads no rapier pose, velocity, contact, query hit or event, no
  `Transform` that physics writes, and no state of an ECS adapter.
- Physics may still run beside the simulation, one way: the simulation's snapshot and events drive kinematic hulls,
  debris and ragdolls ([Presentation physics](deterministic-simulation.md#presentation-physics)). Two players may
  see different debris; that is presentation, not a desync.
- The ECS adapters (for example `regia_framework::det_hover`) are not on the closure. A lockstep simulation calls
  `regia_detsim` directly.

## What each guarantee means

| Guarantee | What it means | Who relies on it |
|---|---|---|
| Cross-arch bits | The same inputs give the same bits on x86-64 and aarch64 (Linux, Windows, macOS, Android). The code is det-scanned and each model has a golden; the targets a golden has been recorded on are listed in its `.detgold` file. | Lockstep games |
| Same build and arch | The same build, on the same CPU architecture, with the same inputs gives the same bits. Two architectures may differ from the first steps. | Servers, replays, client prediction against a server, single-player |
| None | Each client computes its own result; nobody compares it. | Presentation only |

## The models

| Model | Crate and module | Guarantee | Agent methods | Page |
|---|---|---|---|---|
| Hover hull (lockstep) | `regia_detsim::hover`, its host kit `hover::host` | Cross-arch bits (goldens `hover_libm_1000`, `hover_mixed`, `hover_fleet_terrain`) | none: it runs in the game's own simulation | [Hover step (lockstep)](../agents/det-hover.md) |
| Hover hull in an ECS app | `regia_framework::det_hover` | Same build and arch (the step inside is the lockstep one; the ECS glue is not scanned) | `detsim.hover_list`, `detsim.hover_get`, `detsim.hover_step`, `detsim.hover_set_input`, `detsim.hover_probe`, `detsim.hover_hull_check` | [Hover hulls in an ECS app](../agents/det-hover.md#hover-hulls-in-an-ecs-app) |
| Hover craft (physical) | `regia_physics::hover` | Same build and arch | `physics.hovercraft`, `physics.vehicle_input` | [Hover craft](../agents/vehicles.md#hover-craft) |
| Walker (lockstep) | **yes**: `regia_detsim::walker` (walk, run, crouch, jump windows, suit flight; ADR-8510) over a `walker::DetMover`, with `regia_world_geom::walker_mover` (`stage_b`) as the capsule mover; golden `walker_mix`; `detsim.walker_simulate`; the framework character's opt-in `character::lockstep` path | Cross-arch bits (`walker_mix` on x86-64 and aarch64-macos) | none | [Lockstep walker](../agents/det-walker.md) |
| Character (physical) | `regia_framework::character` over `regia_physics::character`; online prediction in `regia_framework::net_character` | Same build and arch | `physics.characters` | [Character physics](../agents/character-physics.md), [Net characters](../agents/net-character.md) |
| Ground vehicles (lockstep, kinematic) | `regia_detsim::ground_vehicle::{tracked, wheeled}` | Cross-arch bits (golden `ground_vehicle_mix`) | `detsim.ground_vehicle_simulate`, `physics.track_step` | [Ground vehicles (lockstep)](../agents/det-ground-vehicles.md) |
| Ground vehicles (lockstep, dynamic: tires, drivetrain, suspension, contact) | `regia_detsim::ground_vehicle::dynamic` | Cross-arch bits (golden `ground_vehicle_dynamic_mix`) | `detsim.ground_vehicle_simulate` (`model: "dynamic"`) | [Ground vehicles (lockstep), Dynamic model](../agents/det-ground-vehicles.md#dynamic-model-adr-10567) |
| Vehicles (physical: tires, drivetrain, suspension) | `regia_physics::vehicle`; online in `regia_framework::net_vehicle` | Same build and arch | `physics.vehicles`, `physics.vehicle_input`, `physics.vehicle_reset`, `physics.vehicle_telemetry` | [Vehicles (agents)](../agents/vehicles.md), [Net vehicles](../agents/net-vehicles.md) |
| Projectiles and aim | `regia_detsim::projectile`, `regia_detsim::aim` | Cross-arch bits (golden `projectile_mix`) | `detsim.projectile_simulate`, `detsim.aim_solve` | [Lockstep projectiles and aim](../agents/det-projectiles.md) |
| Bodies that push each other | `regia_detsim::contact` over `regia_detsim::broadphase` | Cross-arch bits (golden `contact_pile`) | none: the game reports `ContactStats` in its own rows; `sim.det_debug_draw` shows the index | [Contact response](../agents/det-ids-broadphase.md#contact-response) |
| World gravity, air, vacuum, low gravity | `regia_detsim::site_physics::WorldPhysics`, `regia_detsim::lowg` | Cross-arch bits (golden `lowg_ballistic_mixed`) | none | [Model limits and worlds](../agents/det-hover.md#model-limits-and-worlds) |
| Rigid bodies: stacks, joints, ragdolls, cloth, destruction | `regia_physics` | Same build and arch (on a lockstep simulation: not promised, see below) | `physics.stats`, `physics.raycast` | [Physics (agents)](../agents/physics.md) |
| Presentation physics beside a simulation | `regia_framework::sim_bridge::presentation` | None, by design | `sim_bridge.presentation_stats` | [Presentation physics (agents)](../agents/presentation-physics.md) |
| Pixel platformer (2D) | `regia_physics::platformer2d` | Same build and arch (no golden across architectures) | none | [2D: Platformer physics](2d.md#platformer-physics) |

## By genre

| Genre | Network model | Movement to use | Guarantee you get |
|---|---|---|---|
| Strategy and tactics (hundreds of units) | Lockstep | `regia_detsim::ground_vehicle` or `regia_detsim::hover` for units, `regia_detsim::contact` so units push each other, `regia_detsim::projectile` for shots, `regia_nav::det` for paths. Wrecks and debris through presentation physics. | Cross-arch bits |
| Arena shooter | Server-authoritative (recommended) | The physical character (`regia_framework::character`) with `net_character` prediction and lag compensation; `regia_physics` queries for hits; ragdolls anywhere. | Same build and arch on the server |
| Arena shooter | Lockstep (small matches) | `regia_detsim::walker` (ADR-8510) over the capsule mover, and `regia_detsim::projectile`. | Cross-arch bits for what you build on the closure |
| Vehicle combat (hover tanks, armed cars) | Lockstep | `regia_detsim::hover` or `regia_detsim::ground_vehicle`, `regia_detsim::projectile`, `regia_detsim::contact`; explosions and debris through presentation physics. | Cross-arch bits |
| Vehicle combat | Server-authoritative | `regia_physics::hover` or `regia_physics::vehicle` on the server, `net_vehicle` prediction on the owning client. | Same build and arch on the server |
| Platformer | Single-player or local multiplayer | 2D: `regia_physics::platformer2d`. 3D: `regia_framework::character`. | Same build and arch (enough for replays on one machine) |
| Racing | Single-player or server-authoritative | Physical handling: `regia_physics::vehicle` (tires, drivetrain), `net_vehicle` online. | Same build and arch |
| Racing | Lockstep (arcade handling) | `regia_detsim::ground_vehicle::wheeled` (a kinematic bicycle model, no tires or gears). The rapier ray-cast car on a lockstep simulation is measured but not promised (below). | Cross-arch bits |
| Co-op shooter with server authority | Server-authoritative | Physical characters and vehicles on the server, `net_character` and `net_vehicle` on the clients, ragdolls and debris anywhere. A lockstep step (hover, ground vehicle) is still the best model to predict with, because a rollback replays a pure function. | Same build and arch on the server |

## Choosing, step by step

```text
Does every machine run the whole simulation from the players' inputs only (lockstep)?
|
+-- yes: the simulation calls only the lockstep closure.
|   +-- hover hull ................ regia_detsim::hover (+ hover::host for terrain and fleets)
|   +-- tank or car ............... regia_detsim::ground_vehicle (tracked or wheeled; kinematic)
|   +-- person on foot ............ regia_detsim::walker over regia_world_geom::walker_mover (ADR-8510)
|   +-- shell, grenade, bullet .... regia_detsim::projectile (+ regia_detsim::aim)
|   +-- bodies bump each other .... regia_detsim::contact
|   +-- gravity, air, low gravity . regia_detsim::site_physics::WorldPhysics (in the settings handshake)
|   +-- stacks, joints, ragdolls,
|       debris, cloth ............. regia_physics, presentation only; the simulation never reads it back
|
+-- no: a server owns the truth, or the game is single-player.
    +-- physical handling, ragdolls, stacks ... regia_physics on the server (or locally)
    +-- predict your own character or vehicle . regia_framework::net_character / net_vehicle
    +-- a pure model to replay in a rollback .. a regia_detsim step works here too
```

## Rigid bodies on a lockstep simulation: not promised

Rapier gives the same bits across CPU architectures only with `regia_physics`' `physics-cross-platform-determinism`
feature, and only for what has been measured. Brief movement-physics-12 (ADR-8511, landing on the v0.7 line) ran
five rapier scenes for 1200 steps each (a 50-box stack, boxes and capsules sliding down a ramp, a chain of revolute
joints, the character controller over a course, the ray-cast car over a bump strip):

- with the feature: every scene equal per step on x86-64 Linux, aarch64 macOS and x86-64 Windows;
- without the feature: every scene differs between x86-64 and aarch64 within the first 22 steps;
- not measured yet: Android and the Steam Deck; no scene covers multibody joints, continuous collision detection,
  rapier's `parallel` feature, other shapes or other joint kinds.

Regia **does not promise** rigid bodies on a lockstep simulation (ADR-10584). `regia_physics` is presentation-only
in a lockstep game. A game that still puts the measured subset on its simulation does so outside that promise: it
turns the feature on for every player (the feature changes the bits on one machine too, so put the setting in your
content handshake), stays within the measured shapes and joints, and runs its own determinism check on every target
it ships. The feature also switches the whole build to glam's scalar math (the renderer included), which is slower.

## Planned, not available

- Hover client prediction in the netcode (net-sota 1306).
- A feel-parity test between the physical and the lockstep hover.
- Lockstep aircraft beyond suit flight; gravity directions, gravity volumes and spherical gravity.

## Lockstep discs are not a rigid stack

`regia_detsim::contact` (ADR-8563) is the lockstep way for discs to push each other. It is one pass: each pair is
visited once, and `max_push_m` caps that contact, not the body's move for the tick. That is enough for a bump.
It is not a rigid-body stack (ADR-10584).

This is documented behavior, not a defect scheduled for a fix. The test `pressed_stack_100_to_1_does_not_invert`
asserts that a 100:1 pressed stack keeps spawn order, and it is ignored because the solver does not meet it.
Promising stacking would be a contract change of the contact solver (one sim-version step), not a tolerance on
this measurement.

Measured on this setup (static disc, radius 1 m, at the origin; four discs, radius 0.5 m, centres
`1.48 + i * 0.98`; pull 4 m/s² toward −X; step 1/60 s; then one contact pass; push cap 0.25 m; restitution 0;
friction 0; bounce floor 0.5 m/s):

| Masses (kg), slot 0 to 3 | 200 ticks | What happened |
|---|---|---|
| 1, 100, 1, 100 | crossed at tick 60 | Centres `[0.5012444, 1.5042899, 1.2512444, 2.5042899]` m. The third disc has passed through the second, and later passes keep the crossed order because the normal has flipped. |
| 100, 1, 100, 1 | held | Still in spawn order after 200 ticks. |

The same solver splits one pair by inverse mass, including a heavy body of 1000 kg against a light body of 3 kg.
An equal-mass pressed stack of this shape reaches a fixed point. The inversion is the light disc between two
much heavier discs, under a push that does not let up.

What to do instead, in a lockstep game:

- Bump units of similar mass with `regia_detsim::contact`. Do not rest a 1 kg disc between 100 kg discs against
  a static body for many ticks.
- Give a body the solver must not move `inv_mass` 0 (static or kinematic). The solver then never moves that
  body, and the other body takes the whole push. That push is still capped at the moving body's `max_push_m`
  per contact, so a deep overlap can take several passes to clear, and later contacts in the same pass can
  push the body back in. Static status guarantees only that the static body does not move.
- Treat a stack the game cares about as one body. Contact then runs between those bodies, not between the
  parts of the stack.
- For a tower, a pyramid or a 100:1 stack that must not sink, use `regia_physics` on a server or in
  single-player. Spec 15 § 6 is that promise (a 100:1 mass-ratio stack does not sink). Beside a lockstep
  simulation the same bodies are presentation only: the simulation never reads a pose, velocity or contact
  back. Two players may see different debris. That is not a desync.

The contact page states the same limit next to the solver:
[Contact response](../agents/det-ids-broadphase.md#pressed-stacks-are-outside-the-contact-promise).
