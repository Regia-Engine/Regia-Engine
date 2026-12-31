# Spec 15 — Physics (`regia_physics`, rapier3d)

**Milestones:** M14 builds only what cosmetic debris needs (§ 1; dynamic and static bodies; box,
convex-hull and heightfield colliders — no events, joints, queries or character controller). Everything
else, and the acceptance in § 6, is M20.

**Physics v2 (ADR-14144):** the deterministic core that replaces this backend lives in
[spec 142](142-physics-v2.md): `Mode::Strict` / `Mode::Fast`, the `DetMath` providers and the
`regia_phys_core` crate. This spec stays the contract for the shipping `regia_physics` API, which
spec 142 § 9 keeps.

## 1. Integration model
- `PhysicsWorld` resource owns rapier's sets (`RigidBodySet`, `ColliderSet`, `ImpulseJointSet`,
  `MultibodyJointSet`), pipeline, broad/narrow phase, island manager, CCD solver, query pipeline.
  Rapier handles are stored in `RigidBodyHandle`/`ColliderHandle` components (internal, not saved).
- Steps run in `FixedUpdate` (default 60 Hz; project setting). Gravity from `LevelSettings`.
- **Stepping (ADR-14717):** before `Update`, the frame's simulation time becomes zero or more fixed steps under
  `FixedTime::policy`. `StepPolicy::Fixed` (default, the only policy lockstep builds accept: the
  `physics-cross-platform-determinism` feature forces it back with a logged error) runs whole steps of `1 / hz` and banks the
  remainder. `StepPolicy::EvenSplit { max_step }` (Fast-mode physics and presentation only) runs
  `n = min(ceil(delta / max_step), max_substeps)` steps of `delta / n` in integer nanoseconds, the remainder spread a
  nanosecond each over the last steps so no step passes `max_step` and the steps sum to the frame; nothing is banked,
  so `FixedTime::overstep_fraction()` is 1 and interpolation renders the last stepped pose (ADR-14793).
  Under either policy time past `max_substeps` steps is dropped (`FixedTime::dropped_time_total`), and
  `FixedTime::step()` is the running step's length, so the physics `dt` follows it. `PhysicsSettings::step_policy`
  sets the policy each `PreUpdate`; agent `physics.settings` reads and sets it, `physics.stats` reports the last
  frame's steps.
- **One frame, several steps:** gameplay sees a frame as one step. `ExternalForce` acts on every step;
  `ExternalImpulse` and `Teleport` apply once, before the first step, and are consumed only by a frame that stepped
  (a frame with no step keeps them). Physics v2 (`regia_phys_core`) follows the same rules through
  `World::step_frame(&mut FrameInput, &[dt])`: one-shots wait in the caller's `FrameInput` across a zero-step frame,
  while forces and torques, which act over the frame's time, are dropped by it.
- Sync each fixed step:
  1. ECS → rapier: create/remove bodies and colliders for added/removed components; push changed
     `Transform` for `Kinematic` bodies (as next kinematic position) and for teleported bodies (the `Teleport`
     marker, or the explicit `regia_physics::teleport(world, entity, pose, TeleportVelocity::Keep | Clear)`,
     `EntityCommands::teleport`, `ScriptCtx::teleport` and agent `physics.teleport`, ADR-7233: the body's current and
     next poses both become the target, so the jump sweeps nothing, makes no contact, gives a kinematic body no
     velocity and is not interpolated; `Keep` keeps the velocity, `Clear` zeroes it); push changed properties (mass, damping, collider shape...).
  2. `step()`.
  3. rapier → ECS: write positions of `Dynamic` bodies into `Transform` (world → local if parented to a
     non-physics parent; recommended: physics bodies are hierarchy roots — a `Dynamic` body under a
     non-physics parent is warned about once per play session: a `tracing::warn!` and the
     `physics.parented_bodies` counter; `Static`/`Kinematic` bodies under a group node are the normal,
     supported case and are not warned, ADR-5613).
- **Interpolation:** `PostUpdate/PhysicsSync` interpolates rendered transforms of dynamic bodies between
  previous and current fixed-step poses using `FixedTime::overstep_fraction()` (per-body opt-out).
- Conversion between glam and rapier's `glamx`/nalgebra types centralised in `convert.rs`.
- **Sleep, start asleep, mass source and scale (Regia Physics core, ADR-14785).** `regia_phys_core` reports every
  island that falls asleep and every body actually woken (`EventKind::Sleep`/`Wake` in the tick stream,
  `World::sleep_events()`), in body-id order, once per body; an awake body asked to wake reports nothing, and a wake
  requested between steps is delivered with the next step. `BodyDef::start_asleep` creates a dynamic, sleep-enabled body
  asleep with zero velocity and no event; touching start-asleep bodies join one sleeping island at the first contact
  update without waking. Each body's mass is `MassSource::Derived` (shape × density, recomputed on shape or density
  change) or `MassSource::Override { data, rescale }` (`set_mass_data`, `set_mass_override`, `clear_mass_override`).
  `World::set_body_scale` scales the body's kept base geometry (spheres and capsules uniformly only); a derived mass is
  recomputed from the scaled shape, an override with `rescale` is scaled by k = sx·sy·sz (center by S, inertia through
  the second-moment tensor), and one without `rescale` is kept exactly. All of it lives in the optional `SLMS` snapshot
  section, written only when used, so existing snapshots and state hashes are unchanged.

## 2. Components (all `Reflect`, editable)
| Component | Fields |
|---|---|
| `RigidBody` | `kind: Dynamic|Kinematic|Static`, linear/angular damping, gravity scale, `ccd`, `can_sleep`, `locked_axes` (translation/rotation per axis), dominance group, `start_asleep` (dynamic and `can_sleep` only; spawns asleep, ADR-14785) |
| `ColliderScale` (planned, not yet in `regia_physics`) | `Ignore` (default: `Transform` scale does not reach the collider) or `FromTransform { rescale_explicit_mass }` (the collider takes the entity's scale; an explicit `Mass` is scaled by volume when `rescale_explicit_mass` is set and kept otherwise, ADR-14785). Until it lands, `Transform` scale does not reach colliders and `physics.body_mass` reports `rescale: false` |
| `Mass` | `Auto` (from density) or explicit mass + center of mass + principal inertia |
| `Collider` | `shape`, `offset: Transform`, `sensor: bool`, inline friction/restitution/density + combine rules; a `PhysicsMaterialRef(name)` beside it takes the values of a `.physmat.ron` `PhysicsMaterial` from the `PhysicsMaterials` registry (ADR-2424, `docs/formats/physmat.md`), `layer: CollisionLayer`, `active_events` |
| `ColliderShape` | `Box{half_extents}`, `Sphere{radius}`, `Capsule{half_height, radius, axis}`, `Cylinder{half_height, radius, axis}`, `Cone{half_height, radius, axis}`, `ConvexHull{points}`, `TriMesh{vertices, indices}` (static/kinematic only; a `MeshCollider { mesh }` beside a body builds it from a cooked mesh asset, every part of a glTF's model or one mesh by id, LOD 0, with a `MeshColliderStatus`; on a dynamic body the vertices' convex hull, ADR-10569), `HeightField` (terrain, M13/M14), `Compound{shapes: Vec<(Transform, Shape)>}` |
| `Velocity` | linear, angular (read/write) |
| `ExternalForce`, `ExternalImpulse` | applied next step then cleared (impulse) |
| `Joint` | `Fixed`, `Revolute{axis, limits, motor}`, `Prismatic{axis, limits, motor}`, `Spherical{cone limits}`, `Distance{min,max}` (a rope is `min == 0`), `SwingTwist` (ragdoll limbs, spec 93); `connected: Entity`, anchors, `break_force` (Tier 1.5), and a `JointBreakTorque(n)` component beside it for a torque limit (ADR-2424) |
| `CharacterBody` | used by `regia_framework::Character` (see § 4) |

A child entity with a `Collider` and no `RigidBody` attaches to the nearest ancestor body (compound).

## 3. Layers, events, queries
- **Collision layers**: up to 32 named layers defined in `config/physics.ron` with a symmetric
  collision matrix and a separate query matrix; mapped to rapier interaction groups. The editor's layer matrix
  (Project Settings, `editor.physics_layers_edit`, ADR-7233) writes the file in canonical RON; a game loads it with
  `LayerFile::load` + `PhysicsLayers::from_file`. *As built (format v2, ADR-10531, KI-ED-083):* each layer has a
  stable `id` (0 to 31), its mask bit and the number `CollisionLayer::index` stores; removing a layer never renumbers
  the others, and the editor allows it for any layer once no saved scene under `assets/` and no entity of the open
  level names its id (`layer_in_use`). A version 1 file (no `format_version`, layers by name) loads with each id equal
  to its old list index, so colliders saved before keep their layer ([`docs/formats/physics-layers-ron.md`](../formats/physics-layers-ron.md)).
  Replacing the `PhysicsLayers` resource at run time (the editor's collision-matrix write) re-applies the
  new matrix to every existing collider on the next fixed step — the interaction groups are
  written in handle order without rebuilding the colliders, so handles and the broad-phase
  order are kept (ADR-1347), and a collider the new table leaves unchanged is not touched.
- Events (ECS events + routed to scripts as `ScriptEvent`): `CollisionStarted{entity_a,entity_b}`, `CollisionEnded`,
  `TriggerEnter{trigger, other}`, `TriggerExit`, `ContactForce{entity_a,entity_b,total_force}` (threshold per
  collider; routed to both participants' scripts as `ScriptEvent::ContactForce{entity, other, total_force}`, ADR-7233).
  Every event also carries `step` (the fixed step that raised it, `PhysicsStats::steps` after that step) and `seq`
  (its index among that step's physics messages); `PhysicsEvent` carries all six kinds (with `JointBroken`) in one
  channel in `(step, seq)` order, and each typed channel is in that order too (ADR-14783).
  **Delivery guarantee:** a frame that runs N fixed steps delivers every event of all N steps to its `Update`
  readers, in step order; several events for one pair in one frame are all delivered (begin, end, begin), none merged
  or dropped. The frame's fixed steps run back to back before `Update` and message buffers swap once per frame in
  `First`, so step 1's events of a three-step frame are still readable in `Update`. A frame that runs no fixed step
  delivers none; no event is lost to it, events arrive with the frame whose steps raise them. A reader that skips a
  whole frame loses that frame's events (the usual two-frame message lifetime). Agent: `physics.events` (bounded
  log, `since_step`, `kinds`) and `physics.stats` `events_last_frame`. The physics core keeps the same order for a
  host that steps it directly: `World::set_frame_events` collects each step's `TickEvent`s (each with its `step`)
  into one frame list.
  `BodySlept{entity, step}` and `BodyWoke{entity, step}` report a body falling asleep and a sleeping body woken
  (once each, in body order; an awake body woken again reports nothing, ADR-14785).
- Queries (`PhysicsQuery` system param + `ScriptCtx::physics()`): `raycast`, `raycast_all`,
  `shapecast(shape, from, dir, max)`, `overlap(shape, pose)`, `closest_point`, with `QueryFilter
  { layers, exclude_entities, exclude_sensors, predicate }` (set through builder methods). Results return
  `Entity`, point, normal, distance/toi; `closest_point` returns the point, whether the query point is inside, the
  outward surface normal and the signed distance (negative inside; the nearest surface point is
  `query - normal * distance`, ADR-7233).
- Batched queries (ADR-16072): `raycast_batch`, `shapecast_batch` and `overlap_batch` on `WorldQueries` and
  `PhysicsQuery` answer a slice of queries on the compute pool, or on the `TaskExecutor` in `BatchOptions`. Answer `i`
  equals the single call for query `i`, on any number of threads. `physics.stats` reports the last completed frame's
  `queries_last_frame`, `query_batches_last_frame` and `query_ms_last_frame`.
- *As built (ADR-14719):* `Collider.role` is `ColliderRole::{Solid, Sensor, QueryOnly}` (`sensor: true` still means
  `Sensor`; `sensor` with `QueryOnly` is refused). A query-only collider is found by every query but never pairs, so it
  raises no contact or trigger event and has no mass; a query tests only its layer bit against the query mask.
  `Collider.query_shape` is an optional second shape for queries only, within 1 m of the collider's bounds;
  `QueryFilter::geometry(QueryGeometry::Complex)` tests it where present (the collider's shape elsewhere), the default
  `Simple` never does. Both fields are optional in saved scenes; `regia_phys_core` carries the same as `ShapeDef.role`
  and `ShapeDef.query_geometry`, saved in an optional `QGEO` snapshot section.
- Debug draw: colliders (`physics` gizmo group), contacts, joints and center of mass (`regia_physics::debug_draw`, agent `physics.debug_draw {on, kinds}`; free while off, ADR-2424); AABBs are not drawn.

## 4. Character controller
- Wraps rapier's `KinematicCharacterController`: `move_shape(desired_translation)` with
  `max_slope_climb_angle`, `min_slope_slide_angle`, autostep (height, min width, include dynamic
  bodies), snap-to-ground, `offset` (skin width), slide.
- Regia Engine adds: ground detection with ground normal + ground entity, moving-platform support (inherit
  ground body's velocity and yaw), pushing dynamic bodies (apply impulse proportional to character mass;
  `move_character_unpushed` leaves listed bodies to the caller, spec 73 § 6.5),
  ceiling hit detection, landing (`CharacterState::landed_this_frame`, a flag rather than a message). A moving
  platform's yaw rate is reported in `CharacterGround` (and `WorldQueries::yaw_rate`, beside `point_velocity`),
  carries the character's position around the spin axis and turns the character's facing by the platform's yaw
  each fixed step (ADR-10569; an anchored character turns with its parent instead). Over kinematic ground that moves, the
  move has two parts (ADR-5972): the character first moves with the ground, stopped only by what does not move
  with it, then makes its own move over the ground with no time step given to rapier's controller, whose own
  carry for kinematic ground would otherwise add the ground's motion a second time after a contact.
- `samples/physics_lab` (ADR-2424): a headless run of a stack, torque-limited levers, a chain, ice and default boxes on a ramp, a ragdoll drop and the debug draw, with an agent dogfood test, plus a traversal course (swim, vault, mantle, ladder; ADR-2971). The character-controller scenarios are tests, not lab scenes (ADR-5613): stairs, walkable and steep slopes, moving and rotating platforms (jitter under 1 cm) and pushing boxes in `regia_framework/tests/character_physics.rs`, and stairs, ceilings and pushing in `regia_physics/tests/character_controller.rs`. One-way-ish triggers are not built.

## 5. Determinism and performance
- Same build + same platform + same inputs → identical results (rapier is deterministic per platform);
  feature `enhanced-determinism` behind Regia Engine feature `physics-cross-platform-determinism` (off
  by default; costs speed) makes a measured subset of rapier bit-identical across the targets measured
  (ADR-8511). It is not a lockstep promise (ADR-8841).
- Lockstep games (ADR-8841): a lockstep simulation reads only the steps and queries of the lockstep closure
  (`docs/ci/lockstep-closure.toml`: `regia_phys_core`, `regia_detsim`, `regia_world_geom`, `regia_nav::det`, `regia_rules`,
  `regia_net::lockstep`). Rapier output never feeds back: the simulation reads no rapier pose, velocity, contact,
  query hit or event. Hover, ground vehicles, projectiles, body contacts and world gravity have lockstep forms in
  `regia_detsim`; rigid bodies (stacking, joints, ragdolls, cloth, destruction) are presentation-only in a lockstep
  game and are not promised there (ADR-10584).
  `regia_detsim::contact` still pushes discs apart in one pass. It does not promise a resting stack: masses
  1 kg, 100 kg, 1 kg, 100 kg pressed into a static disc at 4 m/s² and 60 Hz have crossed by tick 60, with
  centres `[0.5012444, 1.5042899, 1.2512444, 2.5042899]` m. Masses 100, 1, 100, 1 kg stayed in spawn order
  for 200 ticks of the same press. The alternatives are on the book page "Movement models".
- Measured cross-platform (ADR-8511): with `physics-cross-platform-determinism` five rapier scenarios (stack,
  ramp, revolute chain with limits, character controller, ray-cast car) hash equal per step on the measured
  targets; without it they differ from the first steps. The subset is evidence, not a promise (ADR-8841 (4)): a lockstep game
  that puts rigid bodies on its simulation needs the feature on every peer and stays within it (cuboid and capsule colliders, revolute impulse
  joints, `move_character`, the ray-cast vehicle with the damper tire and the simple drivetrain); other shapes and joints, multibody joints,
  CCD and rapier's `parallel` feature stay presentation-only until a scenario covers them. The feature switches the
  whole build to glam's scalar path (ADR-5176).
- Rapier `parallel` feature off by default (avoids rayon pool contending with the engine pools); ADR to
  revisit if large scenes need it.
- Budgets (desktop reference): 2,000 active dynamic boxes ≤ 4 ms per step; mobile reference: 300 ≤ 4 ms.
- The result does not depend on the thread count or the executor: rapier objects are created in the order their
  components arrived (`regia_ecs::spawn_order`, ADR-1347), removed or rebuilt in rapier handle order (which is that
  insertion order; ADR-2396), and no simulation order comes from a hash map (ADR-870). `PhysicsWorld::state_digest`
  (agent `physics.stats`) hashes every body's pose, velocities and sleep flag so runs can be compared.
- `PhysicsSettings::solver_iterations` (default 4) and `ccd_substeps` (default 1) tune the solver (ADR-870).
- `PhysicsSettings::execution` (`PhysicsExecution`, ADR-16071) picks the core mode (`Strict` by default), the worker
  count of a `Fast` step (0 = automatic) and the two contact counts below which contact updates and the solver stay
  on the calling thread. The result is the same at every setting on one binary. Lockstep builds
  (`physics-cross-platform-determinism`) always step in `Strict` on one thread. `PhysicsStats::step_times` splits the
  last step (sync, broad phase, narrow phase, solver, finalize, events, write-back).
- Removals are recorded by `Remove` observers and applied before the next step, so they are never lost to frames that
  run no fixed step (ADR-870).
- Non-finite numbers never reach rapier (ADR-1507, finishing ADR-383's open half): a NaN or infinite `Transform`
  parks a new body at the origin and is skipped as a kinematic target or `Teleport`; a NaN velocity, force, impulse,
  damping or gravity scale is not pushed, and neither is an explicit mass whose mass or principal
  moments are not finite and strictly positive; a non-finite local transform in a compound-collider chain is
  skipped; a simulated pose that still goes non-finite is never written back to the scene. Every drop is counted in
  `PhysicsStats::non_finite_inputs` (agent `physics.stats`), so a NaN writing bug is visible instead of a pile
  silently falling apart.

## 6. Acceptance (M20)
- Unit tests: create/remove/change shape round trips; layer matrix filtering; events delivered exactly
  once; raycast correctness vs analytic shapes.
- Robustness (ADR-870): a 21-box pyramid and a 16-box tower hold; a 100:1 mass ratio stack does not sink; CCD stops
  400 m/s balls at a 5 cm wall and a CCD ball head-on into a slow ball (a CCD body is swept against the others'
  end-of-step pose, so two fast bodies closing head-on can pass through each other, ADR-1387); ball-joint chains stay within 10 cm, revolute and prismatic limits hold, a
  motor reaches its target velocity; joints come back with their bodies and stay broken after `break_force`;
  resting piles sleep and wake when their floor goes, on impulses, velocity and force edits; removed colliders
  still report their end events; bit-identical runs across processes, executors and 1/2/4/8 compute threads;
  seeded property tests (finite state, nothing under the floor, no energy gain, chains hold).
- Stacking test: 10-box tower stable for 60 s; joint chain sample; the character controller passes the
  scripted checks (reaches top of stairs, does not climb a 60° slope, rides a platform without jitter > 1 cm)
  as the tests named in § 4.

## 7. Destruction level 2 (ADR-1597)

`regia_physics::destruction`, beside the level 1 cosmetic debris (`DebrisSpawner`, unchanged):

- **Asset**: `.destructible.ron` v2, v1 migrates (`docs/formats/destructible.md`): chunks (mass, convex hull, bounds, support
  flag) and bonds (area, anchor, normal, break impulse in N s), cooked from a `.fracture.ron` by
  `regia_asset_pipeline::destructible_cook` or `regia fracture`, or built as a box grid.
- **Break model** (`DestructionWorld`): hits (explosion, projectile, impulse) are applied once per fixed tick in
  queue order; a chunk's impulse is shared by its intact bonds and accumulates; bonds at threshold break in
  (instance, bond) order under `max_breaks_per_tick`; chunks with no intact path to a support chunk collapse.
  Decisions use only IEEE-exact `f32` operations on plain arrays, so they are bit-identical on every platform and
  independent of rapier and the renderer; `BreakEvent`s (seq, tick, ids, seed) are what a server sends and an
  `Authority::Replica` replays to the same `structure_hash`.
- **Rapier side** (`DestructionPhysics`): one fixed body per structure with a hull collider per chunk; a detached
  chunk's collider leaves and a pooled dynamic body takes its place (`max_spawns_per_tick`, `max_active_chunks`,
  sleep / lifetime / kill-height despawn). Debris motion is cosmetic.
- **Hooks**: `DestructionBroke`, `DestructionFxMessage`, `NavmeshInvalidated` messages; agent methods
  `physics.destruction_*` (`book/agents/destruction.md`).
- **Network** (`regia_framework::destruction_net`, feature `net`, ADR-1967): the server decides; a per-peer
  reliable stream carries instance changes, breaks in a short form the replica rebuilds bit for bit, and hash
  checks, after a snapshot for a late joiner, itself paced over ticks with the stream waiting behind it. A replica
  that loses step asks for a new snapshot. ADR-2305: the stream waits on the server per peer and catches up after
  the snapshot; big instances go in pieces; a structure with a relevance anchor goes only to the peers that hold
  the anchor (spec 72), its breaks skipped for the others with the sequence kept; `DestructionDrawPlugin` draws the
  cooked chunk meshes on break; the navmesh source uses the chunks' convex hulls.
- **Acceptance**: the wall-and-bridge sample breaks the same way on every run and platform (pinned hashes in
  `crates/regia_physics/tests/destruction.rs`); a replica replaying the events matches every tick; caps hold.
- **Editor and levels** (ADR-9750, as built): the Fracture panel marks support chunks (clicks, a box, or the
  `.meta`'s `support_below_y` plane, the only rule a re-cook keeps), runs a test break on the saved cook's
  `DestructionWorld` (same `structure_hash` as a game fed the same inputs), draws bonds by break impulse, and
  **Place** spawns a `DestructibleSource { asset, seed }` entity that `DestructionPlugin` defines at play
  (`PreUpdate`, outside the fixed tick). Site sampling (ADR-9870): besides the seeded best-candidate kind and
  explicit/grid sites, `FractureSites::Impact { at, bias }` biases the sites toward a hit (fine debris there, larger
  chunks away; density per unit volume `1/r^bias`, flat within 1 % of the diagonal of the hit, ADR-7550) and `FractureSites::Clusters { clusters, spread }` cuts clumps of fine chunks; the panel exposes both as
  preview choices. The `.meta` (v3, ADR-10569) also stores a box support rule
  (`support_box`: chunks whose bounds touch the box) and the site choice (`sites`: explicit, impact or clusters),
  so both survive a re-cook; the panel's own writing of them is the editor's.
- **Limits** (level 2): intact structures do not move as a whole; collapsing sections break into chunks; bonds
  carry hits, not gravity load. Level 3 (runtime fracture, carving) is a v1.2 candidate.
- **As built (ADR-7431, v0.6 follow-ups):** impact cooldowns are capped at `MAX_IMPACT_COOLDOWNS` (the soonest-ending
  are dropped first) and looked up by binary search; wheel settings are capped at `MAX_VEHICLE_SETTING` (1e9); a static
  collider resized in place forces one rebuild of a vehicle's private world; `vehicle_track::step_for` refuses more than
  `MAX_TRACK_STEPS` steps.

## 8. Backends (ADR-14239)

The public API stays rapier-typed; the seam is internal to `regia_physics` (`src/backend/`, private module):

- **Traits.** `WorldBackend` (wake, step), `BodyOps` (insert, remove, state, kinematic pose, velocity, force,
  impulse), `ShapeOps` (collider insert and remove, parent), `QueryOps` (closest and all ray hits, shape cast,
  shape and box overlap, closest point), `EventSource` (drain the step's events, resolve a pair participant) and
  `JointOps` (insert a core joint from `Joint`, liveness, contacts on or off, last-substep force and torque).
  They are implemented for `PhysicsWorld`; every call site names that type, so dispatch is static and nothing
  is a trait object per body or per contact. A second backend brings its own world type with the same traits.
- **What crosses the seam.** Regia plain types only: the handle components (`RigidBodyHandle`,
  `ColliderHandle`, `JointHandle`: an index and a generation), `ColliderShape`, `Collider`, `RigidBody`, `Mass`, `Joint`,
  `PhysicsLayers`, `(Vec3, Quat)` poses, and the seam's own records (`BodyState`, `RayHitRecord`,
  `ShapeHitRecord`, `PointHitRecord`, `StepParams`, `StepOutcome`). A query's filter crosses as a `QueryScope`
  (layer table, query layer, mask, sensor exclusion, an entity predicate).
- **`backend::rapier`** is the one implementation. The step systems, the body and collider sync, the impulse and
  force writes, `WorldQueries`, the event flush, `sync_joints` and `check_joint_breaks` go through the traits
  (`backend::rapier_joints` builds the rapier joints).
- **Rapier-only capabilities.** These parts of the public API or of the internals reach rapier directly. A second
  backend reports each as unsupported until it implements it; the conformance list's `rapier-only` rows need them.

  | Capability | What reaches rapier |
  |---|---|
  | `world-sets` | `PhysicsWorld`'s public rapier sets (bodies, colliders, joints, islands, phases, pipeline) |
  | `query-pipeline` | `PhysicsWorld::query_pipeline` |
  | `rapier-handle-conversions` | `RigidBodyHandle::from_rapier`/`to_handle`, the collider and joint handle equivalents, `convert` |
  | `shared-shape-conversion` | `shape_to_shared_shape` |
  | `gravity-vector` | the `Gravity` resource's rapier vector |
  | `joints` | `JointHandle::from_rapier`/`to_handle` and the public impulse joint set (core joints go through `JointOps`) |
  | `multibody-joints` | the multibody joint set |
  | `joints-d6` | the per-axis ball joint and joint drives |
  | `character-controller` | `move_character` and the ground probes |
  | `vehicles` | `vehicle`, `vehicle_tire`, `vehicle_trailer`, `vehicle_snapshot`, `vehicle_proving` |
  | `hover`, `aero`, `force-fields`, `pd-controller` | the hover, aerodynamics, force-field and PD body writers |
  | `swept-ccd` | `SweptCcd` and `ccd_step` |
  | `destruction` | the destruction bridge and impact reader |
  | `cloth-colliders` | cloth collision against world colliders |
  | `terrain-tiles` | terrain tile colliders (they use the backend's collider builder) |
  | `contact-query` | contact manifold reads |
  | `debug-draw` | the physics debug-draw collector |
  | `state-digest` | `stream_hooks` state hashing |

- **Conformance list.** `crates/regia_physics/tests/conformance.toml` lists every regia_physics test file, the
  physics tests of dependent crates and the samples that use physics, each tagged `alpha`, `later`, `rapier-only`
  or `2d` with the capabilities it needs. `cargo xtask phys-conformance --check` validates the list (every test file
  listed, `alpha` rows need only alpha capabilities); the default mode runs the `alpha` rows and prints
  `N of M alpha files green (backend <name>)`. A row whose file is behind `#![cfg(feature = ..)]` names those features
  in its `features` field, and a row is green only when `cargo test` succeeds and runs at least one test: libtest
  exits 0 when a filter matches nothing or a feature-gated file compiles empty.
- **Parity harness.** `tests/backend_parity.rs` builds 13 scenes through the public facade on a reference and a
  candidate backend and compares query hits (same entity, distance within 1 mm + 0.1 %, normal within 1°, multi-hit
  lists ordered by distance then entity), events as a set per tick (the facade documents no order between pairs within
  a step), and rest poses (5 mm, 1°). The candidate is the Regia solver, the same backend as the reference; the scene asserts still run.

## 9. Prediction with rewind (ADR-14720)

A predicting peer runs its Physics v2 world ahead of the authority and corrects it when an authoritative
state for a past tick arrives. `regia_phys_core::predict` holds the driver; `regia_physics::prediction` wraps it
for the ECS.

- **Time.** The state at tick `N` is the world after `N` steps (`World::step_count() == N`). The commands stored
  for tick `N` are the ones applied before the step from `N` to `N + 1`.
- **`PredictionSettings`.** `dt`; `window_ticks` (default 32): ticks of history kept; `checkpoint_every`
  (default 1, at most `window_ticks`): ticks between whole-world checkpoints; `max_resim_ticks_per_frame`
  (default 64): steps re-run between two `Predictor::step` calls; `thresholds` (default 1 cm, 0.01 rad,
  5 cm/s, 0.05 rad/s) and per-body `overrides`, kept sorted by `BodyId`; `strict_check` (on in debug builds).
- **`Predictor::step`** applies the tick's `WorldCommand`s, steps the world and records the tracked bodies'
  pose and velocities. On a checkpoint tick it saves the world into a ring of `window_ticks + 1` slots, each
  reusing its byte buffer (`state::snapshot_into`). Once the buffers have grown it allocates nothing beyond
  `World::step` itself.
- **`Predictor::reconcile(tick, authority)`.** The authority is a list of `(BodyId, BodyState)` or a whole-world
  snapshot taken at the tick. Outcomes:
  - every tracked error under its threshold: `Within`, nothing moves;
  - past threshold: restore the newest checkpoint at or before the tick, replay the stored commands to the
    tick, write the authority there, replay to the present while re-recording the history: `Resimulated`
    (with the ticks re-run and the corrected bodies);
  - older than the history: `TooOld`, nothing moves;
  - a rewind that would pass `max_resim_ticks_per_frame`: the error at the tick (authority minus history) is
    applied to the present state and the history restarts at the present: `BudgetExceeded`;
  - a tick after the present is an error (`future_tick`).
  Errors compare squared lengths; orientation compares the squared vector part of `q_auth · conj(q_hist)` (the
  squared sine of half the relative angle, exactly zero for an exact prediction) against a precomputed
  `sin²(θ / 2)`, which keeps sub-milliradian thresholds meaningful in `f32`; the reported angles and lengths go
  through `PinnedLibm`. A re-simulation that fails part-way (a stored command that no longer applies after the
  authority, or an authority snapshot that does not decode) skips what failed, still steps the world back to the
  present, restarts the history at the next `step` and returns the first error.
- **Events while re-simulating are not live.** They already happened (or did not) when the ticks first ran.
  The continuous-collision hits and sensor crossings of re-run steps go to `Predictor::replayed_events`.
  Contact begin/end, sleep and wake events are not exposed per step by `World` yet, so a re-simulation drops
  them.
- **Strict check.** Re-running the ticks before the authority must reproduce the recorded history bit for bit;
  a mismatch (the host changed the world outside the command store) is counted in
  `PredictionStats::history_mismatches`, and with `strict_check` set it is also a debug assertion.
- **Presentation.** `Resimulated` and `BudgetExceeded` list each corrected body's pose before and after;
  the facade hands those to a `CorrectionSmoother`, so the drawn pose blends from what was shown toward the
  corrected simulation while the simulation itself stays exact.
- **Facade.** `PhysicsPrediction` (resource) owns a `World`, the predictor, the smoother and sorted
  entity-to-body bindings. It needs the Physics v2 backend: the rapier backend has no bit-exact save and
  restore, so `PhysicsPrediction::new` answers `unsupported_backend` for it. Agent methods:
  `physics.prediction_stats`, `physics.prediction_inject` (development builds only), which adds an error at
  a past tick and reconciles, and `physics.prediction_tiered`, which configures or inspects distance-tiered
  prediction (`book/agents/physics-prediction.md`).
- **Distance-tiered prediction (ADR-16727, opt-in, default off).** When `PredictionSettings::tiered.enabled` is
  set, `Predictor` classifies tracked islands by minimum squared distance to the focus points (`focus_positions`
  plus `focus_bodies`, whose islands stay pinned to `Near`) with outward hysteresis (`hysteresis_m`):
  `Near` (`<= near_radius_m`) re-simulates selectively through `World::step_body_subset` (skipping narrow-phase,
  support solving, constraint solving and integration for Mid/Far islands, or skipping rewind completely when no
  Near body disagreed), `Mid` (`<= mid_radius_m`) carries the authority delta onto the present pose and blends
  through `CorrectionSmoother::correct_with_blend`, and `Far` (`> mid_radius_m`) linearly extrapolates through
  `extrapolate_body_state` (clamped to `max_extrapolate_ticks`, optional gravity). `CorrectionSmoother` also
  provides `correct_in_parent`, `display_in_parent` and `interpolate_in_parent` for riders on moving bodies.
- **Determinism.** Plain Rust on the deterministic path; no hash-map iteration, entity and body order
  throughout. `tests/predict_rewind.rs` pins the `StateHash` after 600 ticks with 10 authorities (three past
  threshold, one too old, one over budget).
- **Scope and pushed-prop bridge (ADR-16963).** `PhysicsPrediction` also provides the subset-stepping,
  checkpoint/restore (`capture_checkpoint`, `restore_checkpoint`), kinematic proxy target (`set_kinematic_target`),
  rate-clamped smoothing (`smooth_entity_transition`, `display_for`) and island-neighbor helpers used by
  `regia_framework::net_body` for opt-in client-side contact prediction of pushed `ReplicatedBody` props
  (spec 73 § 6.5). `smoother_offset` and `shorten_smoother_offset` let the caller account for
  movement toward the displayed pose without changing simulation state or crossing zero
  (ADR-17083). Whole-world networked rigid-body rollback, ragdolls and destruction remain out of scope.

## 10. Capture hook (ADR-14718)

A narrow per-step hook a physics recorder, a debugger or an agent probe reads the simulation through. It reports;
it never changes the simulation.

- **Contract.** A `StepObserver` (`regia_phys_core::capture`) names its `CaptureChannels` and is called with a
  `StepInfo` (the world's step count after the step, the fixed `dt`, the step's index within the current frame and,
  for sub-step calls, the solver sub-step index) and a `StepView` after every fixed step. When `solver_substeps()`
  is true it is also called after every solver sub-step. The view lends read-only records for the enabled channels
  only: a disabled channel's accessor returns `None`, and records are visited through callbacks, so nothing is
  copied unless the observer copies it.
- **Channels.** `BODIES` (pose, velocities, awake, type, mass), `SHAPES` (bounds, material, filter bits and a
  revision; `changed_since(step)` visits only the shapes changed at or after a step), `CONTACTS` (pair, normal, up
  to four points), `QUERIES` (every query run through a tapped query world, with its hits), `JOINTS` (type, bodies,
  error, impulse, broken), `CHARACTERS` (every tapped swept move), `BROADPHASE` (proxy bounds) and `USER` (gameplay
  debug draws: sphere, box, line, arrow, text, each with a tag, a color and an optional entity). The default set is
  bodies, shapes, contacts and user. `StepView::supported()` says what the backend fills; a supported-but-empty
  channel returns an empty set, not `None`.
- **Core world.** `World::set_observer`, `take_observer`, `has_observer`, `capture_channels`, `begin_frame` (resets
  the frame index) and `capture_user_draw`. Sub-step calls carry `BODIES` only and come from the reference
  solver's base-rate batch: islands on a 2x or 4x priority rate solve in a later batch of the same step, and the
  Fast-mode wide solver makes no sub-step calls. Query and character taps report
  only when their bit is set: `UnifiedQueryWorld` picks up the world's tap (`with_capture` overrides it) and
  `SweptSlide::set_capture` names the mover.
- **Facade.** The `capture` feature of `regia_physics` adds `capture::PhysicsCapture` (a resource: `attach`,
  `detach`, `is_attached`, `channels`; changes apply in a system just before the next `step_physics`, which also starts a
  new frame when the app's frame count moved; a system just after `step_physics` reports the step, so its signature
  is unchanged) and `capture::draw_{sphere,box,line,arrow,text}`, which queue a USER draw
  for the next captured step and return at once when no attached observer has USER enabled. `WorldBackend` gains
  `set_step_observer` and `capture_begin_frame`. The rapier backend fills bodies (ids are entity bits), shapes,
  contacts, joints (never `broken`) and user (`RAPIER_SUPPORTED`); it makes no sub-step, query, character or
  broadphase calls, and BROADPHASE returns an empty set. The phys_core backend forwards to `World::set_observer`.
- **Cost.** With no observer the step pays one branch and allocates nothing. Without the `capture` feature the
  facade module, the resource and the step-side call are compiled out; `regia_agent` enables the feature.
- **Determinism.** The observer is not part of the world's `Snapshot` or `StateHash`, a cloned world carries none,
  and Strict worlds accept one: a Strict world steps to the same hash with an all-channels observer attached as
  without (`strict_hash_unchanged_by_capture`, 600 steps).
- **Agent protocol.** `physics.capture_probe` runs a fixed scene with a counting observer and returns per-channel
  record counts and bytes; `physics.stats` reports `capture_attached` and `capture_channels`
  (`book/agents/physics-capture.md`).

### G11 — presentation debris and ragdolls (ADR-15598)

A host can pass copied poses and impulses to an independently stepped
`regia_physics::presentation::PresentationWorld`. Its Fast solver owns all visual bodies and
constraints. Ballistic debris, rigid debris and ragdolls share a body budget. The scene also
caps live joints and spawn attempts per visual step. The renderer reads poses using local
handles that expire with the effect. The agent guide describes the live inspection and preview
methods. [Presentation debris and ragdolls](../../book/agents/presentation-world.md)

### Contact queries and report-only contacts (ADR-16082)

A game that applies its own collision response reads contacts from geometry-only queries. They reuse
the physics core's narrow phase for normals and separations. Queries reconstruct geometric witness
points for a sphere contained in a hull, convert hull/triangle surface anchors to geometric
midpoints, and fill degenerate capsule contacts from analytic segment
distances. The solver's cached anchors and degeneracy culls remain unchanged (ADR-16159).

- **Overlap with contacts.** `WorldQueries::overlap_contacts(shape, pose, ContactQueryOptions, filter)` and
  `collider_contacts(entity, ...)` return a `ContactManifold` per overlapping collider and part pair: up to four
  `ContactPoint { point, on_query, on_other, separation, feature_id, triangle_index }` and a normal from the query
  to the other collider. Negative separation is penetration; against meshes and height fields it is geometric
  (the solver's 5 mm mesh rest offset is added back). `margin` (at most 0.02 m) also reports near points.
- **Sweep with contacts.** `sweep_contacts(shape, from, direction, max_distance, SweepOptions, filter)` returns
  `SweepContact { toi, normal, on_query, on_other, manifolds }` for the first hit, or every hit in time-of-impact
  order with `all_hits`. The manifolds are taken at the impact pose with a 0.01 m margin, so depth is about zero.
- **Signed distance.** `signed_distance(shape, pose, max_distance, filter)` returns one `SignedDistance` per
  collider within range (negative when overlapping) with the separating normal and witness points;
  `closest_signed_distance` returns the nearest.
- **Order.** Results are sorted by collider handle, then by part, then by point index: identical on every machine.
  The `_batch` forms take a slice of inputs, run chunks on the task pool and return results in input order,
  identical to the serial calls at every worker count.
- **Report-only contacts.** `PhysicsWorld::set_report_only_rules(ReportOnlyRules)` names collider pairs, and layer
  groups (a pair is covered when either membership has a bit in `groups`). At the start of each step, before the
  solver, the manifolds of covered pairs are computed and exposed by `PhysicsWorld::reported_contacts()`, ordered by
  pair. The physics core never pairs covered bodies, so the solver applies no response; existing contacts are dropped
  when the rules change. Rules act per body pair. The pre-solve contact hook is unchanged.
- **Backends.** All of the above runs on `phys_v2`. Under the legacy `rapier` feature the queries return
  `ContactQueryError::Unsupported` and report-only rules have no effect.
- **Agent protocol.** `physics.overlap_contacts`, `physics.sweep_contacts`, `physics.signed_distance`,
  `physics.report_only`, `physics.report_only_set` ([guide](../../book/agents/physics-contact-queries.md)).

### Reusable contact batches (ADR-16159)

The ECS-free `regia_phys_core::query::contacts` API exposes borrowed shape/pose/filter inputs and
caller-owned result ranges into one contact Vec through `UnifiedQueryWorld`. Its single and fixed
16-query-chunk executor forms share the scalar pair adapter with the ECS facade. Backends expose
optional contact hooks, returning `Unsupported` by default. `regia_physics::ContactBatchQuery` and
`ContactBatch` add per-query filters and retained buffers beside the existing allocating signature.
Depth is geometric separation along the returned manifold normal; mesh/height-field targets remain
surfaces. The [batch guide](../../book/agents/physics-contact-batch.md) specifies geometry methods,
iteration thresholds, buffer warm-up and the read-only `physics.overlap_contacts_batch` protocol.


## Collision-aware hull cooking (ADR-15487, ADR-17335)

`convex_decomposition::collision_aware` is an additive pure Rust adaptation of CoACD's MIT cost, MCTS and merge code. Existing hull and capped clipping/BVH helpers replace all upstream third-party geometry. The default remains the existing voxel-volume splitter. No frozen asset settings or hull-set encoding change.

`Params` controls normalized length threshold, maximum hulls, surface sample count, seed, MCTS budget/branching/depth, actual cut depth and merge pass. The cost is the maximum of sampled bidirectional surface Hausdorff distance and 0.3 times the volume-difference sphere radius. Coordinates are normalized by the source's largest extent. Every vertex and triangle centroid is sampled, plus area-weighted random points. This is a sampling estimate, not a certified continuous error bound. Merge scoring retains all post-cut leaf meshes, sums their disjoint volumes, and filters internal cut interfaces using generalized winding-number probes (`2e-6` normalized) against sibling leaves.

Closed, consistently wound input only; all-inward input is flipped. Malformed, empty, flat, open and nonmanifold inputs fail with stable codes. Hull/depth/search limits may prevent meeting quality; the raw API and agent method expose `threshold_met: false`, while the asset cook rejects it. Same build/platform and ordered inputs plus seed produce identical hulls and operation stats. Runtime simulation is unchanged.

`collision_cook::{hulls_for_cooked_mesh_with_backend,cook_collision_sub_assets_with_backend}` take an in-memory `CollisionBackend`; old wrappers choose `Voxel`. Backend and all new parameters enter the cache key. `physics.decompose { asset | mesh, params? }` returns full hull geometry and stats; heavy and read-only, with a deferred worker reply and one active cook per world. See `book/agents/collision-aware-decomposition.md` and `book/user-guide/collision-cooking.md`. Acceptance: closed L-block, torus and bowl meet sampled concavity, bowl merge reduces hull count while keeping exterior-union distance within threshold, torus seeded output repeats, restrictive hull limits report unmet quality, malformed mesh fuzz mutations never panic, and an A/B table uses one normalized `f64` exterior-union distance evaluator (`measure_concavity`).
