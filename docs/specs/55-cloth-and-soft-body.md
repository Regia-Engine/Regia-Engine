# Spec 55: Cloth, skinned cloth and soft bodies

Status: proposed (ADR-1579; § 11 learned GPU cloth added by ADR-15602 and ADR-15607). Target rungs: v0.4.x (§§ 2–10 CPU cloth and soft bodies) and v0.9.6 (§ 11 learned GPU cloth for character clothing). Crate `regia_physics`, module `cloth` (`cloth/mod.rs` with submodules `skin`, `asset`, `wind`, `selfcol`, `soft`, `snapshot`, `lod`, `maps`, plus v0.9.6 `garment` and feature-gated `learned`). Extends `specs/15-physics.md`; agent surface per `specs/23-agent-native.md`; garment formats in [garment.md](../formats/garment.md).
Reviewed: integ/specs (ADR-1585), 2026-10-28.
Built baseline: `regia_physics::cloth` (XPBD cloth and ropes, `ClothSet`, `ClothPlugin`), `regia_agent::cloth`
(`physics.cloth_stats`), `book/agents/cloth.md`, `regia_framework::skinning` (§ 1.1).

Source area: runtime-physics/runtime-physics-cloth-deformables, runtime-characters/runtime-characters-cloth-assets.

## 1. Purpose and scope

Capes, skirts, coats, flags and soft props need to follow a skinned character, collide with the body and the
rigid world, and be authored as per-vertex data rather than code. The shipped CPU solver already simulates
free-standing cloth and ropes; this spec adds cloth bound to a skinned mesh, authored and cooked cloth assets,
self-collision, wind, collision against the rigid world, volume-preserving soft bodies, LOD and agent methods.

Not in scope: rigid bodies and ragdolls (`specs/15`), hair and strands (spring bones, `specs/17`), fluids and
rigid fracture, and baked cloth (§ 13). The deterministic XPBD and soft-body
solvers of §§ 2–10 (including optional per-edge and stress-guided re-meshed cloth tearing of § 2.5, ADR-17299) run on
the CPU; § 11 (v0.9.6, ADR-15602) adds the cosmetic learned GPU cloth solver for character clothing (the learned solver
does not tear).

### 1.1 Baseline (implemented, spec records gaps)

`regia_physics::cloth` (`cloth.rs`): `ClothSolver` with XPBD particles, fixed step `ClothConfig.time_step`,
substeps (<= `MAX_SUBSTEPS` = 256), Gauss-Seidel iterations (<= `MAX_ITERATIONS` = 64), loops in insertion order;
`ClothConfig { gravity, time_step, substeps, iterations, damping, thickness, max_steps_per_call }` (excess steps are
dropped and counted in `ClothStats::dropped_steps`); builders `add_particle`, `add_distance`, `add_bend`, `add_grid`
(`ClothGrid`), `add_rope` (`ClothRope`); `pin`, `set_inv_mass`, `set_position`, `set_velocity`; colliders
`ClothCollider { shape: ClothShape, friction }` with `ClothShape::{Sphere, Capsule, Plane}`, treated as static within
a step; `stats() -> ClothStats`; `state_digest()` (64-bit FNV-1a of positions, velocities, inverse masses, step
count); `ClothError` with `code()` strings `cloth_non_finite`, `cloth_negative`, `cloth_particle_out_of_range`,
`cloth_collider_out_of_range`, `cloth_repeated_particle`, `cloth_degenerate`, `cloth_invalid_config`; `ClothSet`
(named solvers, insertion order, `step_all`); `ClothPlugin` stepping in `FixedUpdate`. Agent:
`physics.cloth_stats { name? }` (`regia_agent::cloth::install_cloth_methods`, `F0003` for an unknown name, `F0002`
for a bad param, `{ plugin: false }` without the plugin). Skinning: `regia_framework::skinning`
(`SkinnedMeshPlugin`) publishes palettes from `regia_animation::{SkinnedMesh, SkinPalette}` or from joint world
transforms (`SkinnedMesh::palette_from_joint_worlds`). Rigid queries: `regia_physics` `overlap(shape, pose,
QueryFilter)` with `from_layer` and `exclude_sensors`; layers from `config/physics.ron` (`PhysicsLayers`);
`ExternalImpulse { impulse, torque_impulse }`.

| Capability | Baseline | New here |
|---|---|---|
| Constraints | distance (stretch, shear, rope skip-one), dihedral bend | pose constraints (reach, standoff, pose pull), tethers, strain caps, tetra volume, pressure, shape-match clusters |
| Colliders | sphere, capsule, plane; static within a step | moving colliders (previous pose); boxes, hulls and triangles through world snapshots (§ 2.4) |
| Self-collision | none | particle spheres or vertex-triangle (§ 2.6) |
| Forces | gravity, damping | wind fields with drag and lift (§ 2.7) |
| Character link | caller moves pinned particles | skin binding, blend, teleport reset, body proxies (§ 2.2) |
| Assets | none | `.cloth.ron`, `.soft.ron`, cooked `.cloth.bin` / `.soft.bin` (§ 4) |
| Agent | `physics.cloth_stats` | `physics.cloth_*` methods (§ 5); `physics.cloth_stats` unchanged |

**Compatibility.** `ClothConfig`, `ClothCollider` and `ClothShape` keep their shape (new data lives in new types,
so no struct literal or exhaustive match breaks). `ClothError` gains variants: hosts that match it exhaustively
must add an arm (an Upgrade note for the lead's release fragment).

## 2. Model

Terms: **sim mesh** (the coarse triangle mesh that is simulated), **render mesh** (the visible mesh, bound to the
sim mesh), **pose target** (where a particle would be if it were only skinned), **vertex map** (a per-vertex float
array on the sim mesh), **body proxy** (a sphere or capsule collider that follows a joint), **world snapshot** (a
read-only copy of nearby rigid shapes taken once per fixed step), **soft body** (a closed-surface or volumetric
deformable).

### 2.1 Components and resources

| Item | Kind | Role |
|---|---|---|
| `ClothAsset` | asset (`.cloth.ron` -> `.cloth.bin`) | Sim mesh, vertex maps, constraint sets, parameters, LODs, render binding |
| `ClothSim` | component | Instance: asset handle, owner `SkinnedMesh` entity (optional), parameter overrides, collision layer name, solver name in `ClothSet` |
| `ClothBodyProxy` | component on joint entities | Sphere or capsule that follows the joint |
| `WindField` | component (with `Transform`) | Directional, radial or vortex wind (§ 2.7) |
| `SoftAsset` / `SoftSim` | asset (`.soft.ron`) / component | Soft-body counterparts (§ 2.8) |
| `ClothSet` | resource (baseline) | Named solvers, stepped in insertion order |
| `ClothOutput` | component (written by the plugin) | Output positions and normals, previous and current, for interpolation |

`ClothSim` has a state (§ 2.9) and a blend `b` in `[0, 1]` (0 = pure pose, 1 = pure simulation) the game may drive.

### 2.2 Skinned cloth

A cloth bound to a skinned mesh keeps one `PoseTarget { position, normal }` per sim vertex: the skinned
world-space position and normal for the current pose. `regia_physics` cannot depend on `regia_animation` (both are
Systems-layer crates with no allowed edge), so the solver takes targets as plain data
(`ClothSolver::set_pose_targets`). The glue system `sync_cloth_pose` lives in `regia_framework` (Gameplay layer):
it reads the palette `SkinnedMeshPlugin` already publishes, skins the sim mesh with its joint weights (<= 4
influences, the same joint-matrix maths as `regia_framework::skinning`), and calls the solver.

Vertex maps that bind cloth to the pose (all per sim vertex):

| Map | Range | Meaning |
|---|---|---|
| `reach` | meters, >= 0 | Radius of the sphere around the pose target the particle must stay inside; 0 makes the vertex follow the pose exactly (inverse mass 0). |
| `standoff` | meters, signed | The particle must satisfy `dot(x - target, n) >= -standoff` (`n` = pose normal): a half-space that keeps cloth outside the body. Ignored where `reach` is 0. |
| `pose_pull` | `[0, 1]` | Strength of a soft XPBD attachment to the pose target: compliance `pull_compliance / max(pose_pull, 1e-6)`; 0 means no pull. Multiplied at runtime by `ClothSim.pull_scale`. |
| `sim_mix` | `[0, 1]` | Per-vertex mix of simulated and pose position in the output (0 = skinned). |
| `mass_scale` | `> 0` | Multiplies particle mass (default 1). |

Decision (ADR-1585): maps store meters directly; there is no percentage paint scale. Editors show meters.

Per substep (extending the baseline loop):

1. Pose targets are linearly interpolated between the previous and current fixed step for the substep fraction,
   so fast animation is not one teleport per step.
2. Free particles integrate gravity, wind and damping as in the baseline. **Root inertia:** the displacement of
   the cloth's root joint (translation, and rotation about it) over the substep is applied to free particles
   scaled by `1 - inertia_scale` (`inertia_scale` in `[0, 1]`, default 1 = full world-space inertia; 0 = the
   cloth moves rigidly with the root, so a sprint does not stretch a cape behind the character).
3. Constraint order: distance, bend, tethers, then pose constraints (pull as a soft attachment, then the hard
   `reach` sphere projection, then the hard `standoff` half-space), then self-collision (§ 2.6), then colliders
   (last, as in the baseline), then strain caps (§ 2.3).
4. Velocities and contacts as in the baseline.

Output: `p_out = lerp(pose_target, p_sim, b * sim_mix)`; normals recomputed from `p_out` (area-weighted, fixed
triangle order). Vertices with `reach == 0` equal the pose target exactly.

**Teleport.** If the root moves more than `teleport_distance` (default 2.0 m) in one fixed step, or the game calls
`reset`, all particles snap to their targets, velocities are zeroed, self-collision history is cleared and the
state becomes `Settling`.

**Render binding.** Each render vertex of the cloth section stores `(sim triangle, u, v, d)`: the barycentric
point of the sim triangle plus `d` along its interpolated normal (cooked, § 4.3). The cooker splits the cloth
section out of the render mesh into its own mesh, drawn by a separate, unskinned `MeshRenderer` entity owned by the
`ClothSim`; the rest of the character stays on the normal skinned path. Decision (ADR-1585): v1 updates that mesh by
publishing a new `Arc<CpuMesh>` for the section each rendered frame (the renderer uploads by `Arc` identity into its
mesh arena today); an in-place dynamic vertex buffer is a renderer follow-up (§ 13) and the budget in § 10 counts
the upload.

### 2.3 Parameters

`ClothParams` (asset defaults, overridable per `ClothSim`, editable through `physics.cloth_set_params`). Fields
with baseline meaning are copied into the solver's `ClothConfig`; the rest live in a new `ClothTuning` held by the
solver.

| Field | Default | Range | Meaning |
|---|---|---|---|
| `gravity_scale`, `gravity_override` | 1.0, none | -4..4 | Scale or replace the config gravity |
| `damping` | 0.1 /s | 0..20 | Baseline |
| `stretch_compliance`, `shear_compliance`, `bend_compliance` | 0, 1e-4, 1e-2 | >= 0 | Baseline; cook time only today: a `ClothSim` override does not change a built solver (ADR-2250) |
| `substeps`, `iterations` | 8, 1 | baseline limits | Baseline; LOD scales them |
| `pull_compliance` | 1e-3 | >= 0 | Pose-pull softness |
| `inertia_scale` | 1.0 | 0..1 | § 2.2 |
| `strain_cap` | none | `(max >= 1, min in 0..1)` | Optional hard cap on edge length ratios, projected after the last iteration |
| `tether` | none | `scale >= 1` | Each free particle stays within `scale` times its rest path length from its nearest zero-reach vertex (long-range attachments, § 12) |
| `collision_thickness` | 0.01 m | >= 0 | Baseline `thickness` |
| `friction` | 0.3 | 0..2 | Reserved: validated, not yet read; contacts use the collider's friction (ADR-2250) |
| `self_collision` | `Off` | | § 2.6 |
| `wind_model` | `Aerodynamic { drag: 1.0, lift: 0.3 }` | | § 2.7 |
| `air_density` | 1.2 kg/m^3 | > 0 | For aerodynamic forces |
| `teleport_distance` | 2.0 m | > 0 | § 2.2 |
| `tear` | none | | § 2.5 |

Named starting points in the editor and agent (`light_fabric`, `heavy_fabric`, `stiff_fabric`, `elastic`, `chain`)
are plain data shipped as example assets; their numbers are authoring choices, not engine behavior.

### 2.4 Body and world collision

**Body proxies.** `ClothBodyProxy` entities give sphere or capsule colliders in world space. The glue system
`sync_cloth_colliders` (`regia_framework`) updates them each fixed step through `ClothSolver::set_collider` and
records the previous shape with the new `ClothSolver::set_collider_previous(index, ClothShape)`. A cloth asset lists
the proxy names it collides with; by default it uses every proxy under the same skinned root.

**Moving colliders.** Contact friction and push direction use the collider's velocity at the contact point,
derived from previous to current shape. A collider whose per-step travel exceeds `collision_thickness` is tested
swept (inflated by its travel). This replaces the baseline "colliders are static within a step". Built (ADR-2425):
when a collider's surface at a particle moves more than the thickness within one substep and the end test misses,
the particle's path relative to the collider is sampled (one sample per thickness, at most 16); at the first sample
that enters from outside the particle is pushed out and carried with the collider. Triangle lists are not swept.

**World snapshots.** Once per fixed step, after the rigid step and before cloth, the plugin builds a
`WorldSnapshot` per solver:

1. `overlap` query with a box around the solver's particle bounds grown by `snapshot_margin` (0.5 m), filtered by
   the cloth's layer (`ClothSim.layer`, default `"default"`, resolved through `PhysicsLayers`) and
   `exclude_sensors()`.
2. Each hit becomes `SnapshotShape { key: SpawnKey, kind, prev, cur, friction }`, `key` = the collider's
   spawn-arrival key (`regia_ecs::spawn_order::SpawnKey`, ADR-1347; never entity bits — they are reserved by
   parallel `Commands` in thread-timing order — and never an `EntityGuid`, which a runtime-spawned prefab draws
   at random).
   Kinds: sphere, capsule, box, convex hull (at most 64
   vertices and at most 64 unique outward planes `n · x <= d`; a larger cloud, a flat cloud, or more planes use the
   bounding box), plane, static triangle list (heightfield or trimesh, at most
   `snapshot_triangles_max` = 4,096, nearest to the cloth first).
3. Sorted by `key`, then frozen. The solver reads only the snapshot and never touches the rigid sets, so solvers can
   step in parallel. Boxes, hulls and triangles exist only in snapshots; `ClothShape` is unchanged.

Response is one-way by default. With `reaction: true` per solver, contact impulses against dynamic bodies are summed,
capped per body per step (`max_reaction_impulse`, 5 N*s) and added as `ExternalImpulse` for the next rigid step, with
the contacts' torque about the body's center of mass scaled by the same cap factor (ADR-2425,
`ClothSolver::take_reaction_wrench`); off
by default because coupling at different substep rates can be unstable. Hull and box contacts project to the closest
point with the baseline "push out to thickness, no launch speed" rule; triangle contacts use the face normal on the
front side; particles that start behind a thin triangle are not rescued in v1.

### 2.5 Tearing (optional)

Off by default. Two deterministic CPU XPBD modes are available:

- **Per-edge cut:** With `tear: Some(TearParams { strain, max_per_step })` a distance constraint whose length ratio
  exceeds `strain` (default 2.0) at the end of a fixed step is switched off (infinite compliance). At most
  `max_per_step` are cut per step, in ascending constraint index. Sim triangles using a cut edge are hidden and their
  render triangles dropped from the section's index list; vertices are not split. Writes
  `ClothTorn { constraint, step }` (`ClothTear { entity, constraint, step }` in ECS). Edges touching a pinned or
  zero-reach vertex never tear.
- **Stress-guided re-meshed tearing (ADR-17299):** Configured via `ClothSolver::set_remesh_tear(Some(RemeshTearParams))`
  (also on `ClothPreview`, `GarmentSim::remesh_tear`, and agent `cloth.tear_set`). At the end of each fixed step that
  passed the runaway guard, each visible triangle evaluates its 2D deformation gradient and principal tensile stretch
  `lambda_1`. When no triangle exceeds `toughness` (> 1.0), the pass exits with zero heap allocations. Otherwise free
  vertices assemble the separation tensor (O'Brien & Hodgins 1999) with a crack-tip tensile fallback (Pfaff et al.
  2014), duplicate the fracture vertex, split straddling triangles and their opposite neighbors along the orthogonal
  fracture plane (zero T-junctions; sliver snapping via `min_edge_length` and `snap_fraction`), interpolate UVs,
  layers, and pose maps, conserve mass, and rebuild affected distance, membrane, and dihedral bend constraints while
  preserving garment stitches and pins. Remeshing is bounded by `max_splits_per_step` and `max_added_particles`; when a
  step spends its remesh budget and `fallback_per_edge` is true, remaining over-strained links fall back to per-edge
  cuts (capped by `max_fallback_per_step`). Writes `ClothRemeshTear` (and streams `"cloth.tear"` in `AgentEventLog`).
  Renderer dynamic index/vertex capacity rewrites in-capacity topology updates in place without steady-state buffer
  allocation. Agent methods: `cloth.tear_get`, `cloth.tear_set`, and `physics.cloth_preview` (`remesh_tear`); see
  `book/agents/cloth-tearing.md`.

For cloth with independent distance springs, a cut must also leave each child triangle with a shortest
rest altitude of at least `max(min_edge_length, snap_fraction * longest_child_side)` (ADR-17415).
Check both children of every face sharing the edge before adding the midpoint.
A thinner triangle amplifies small changes in spring length into large
transverse strains. Membranes couple the three edge elongations through the triangle's compliance matrix
and keep the existing segment length and rest area checks.

### 2.6 Self-collision

`SelfCollision::{Off, Spheres { radius }, VertexTriangle { radius }}`:

- `Spheres`: particle pairs closer than `2r` are pushed apart along their separation, split by inverse mass.
- `VertexTriangle` (built, ADR-2425; before it ran as `Spheres`, ADR-1672, ADR-2250): a particle within `r` of a triangle's plane and inside its prism is pushed to the side it was on
  at the start of the step (signed distance sign kept), which handles folds and layered garments. About 3x the
  cost of `Spheres`. Triangles are hashed into every grid cell their box covers; the separating normal velocity of
  touched pairs is removed after each substep (inelastic contact); `self_crossings` counts pairs left crossed.

Shared rules: pairs within `exclude_rings` edge hops (default 2) and pairs closer than the contact distance at rest
are skipped. Broad phase: a uniform grid with cell size `max(2r, longest sim edge)`, counting sort by (cell,
particle), pairs visited in ascending `(i, j)`; no hash-map order is observable; rebuilt once per substep. As built
(ADR-5640): the grid is hashed into a power-of-two table (counting-sorted, still no observable map order), and one
long edge no longer sets the cell: `Spheres` uses `max(1.5 × reach, median rest edge)` and `VertexTriangle`
`max(2 × 1.5 × reach, typical edge / 3)`, where `reach` is the contact distance plus the layer gap. Garment
layers: a per-vertex `layer: u8` (default 0); pairs on different layers keep an extra `layer_gap` (default `2r`) on
the side given by layer order. As built (ADR-2425): the side is the step-start side for every pair, and a pair across
layers moves only its outer side (the inner side gets zero inverse mass), so inner layers push outer layers and never
the reverse. At most `self_pairs_max` (8 per particle on average) contacts per substep; the rest
count in `dropped_self_pairs`. Self friction `self_friction` (0.2).

### 2.7 Wind

`WindField` variants: `Directional { speed }` (along the entity's forward, inside its volume or everywhere when
`volume: None`); `Radial { strength, falloff }` (away from the center, or toward it when negative, magnitude
`strength * (1 - d/R)^falloff`); `Vortex { strength, axis, falloff }` (tangential about the local axis). Optional
`gust: Some(Gust { amplitude, period_steps, seed })` modulates speed with a pure function of `(seed, fixed step
counter, quantized position)`: an integer hash and smoothstep blend, no trigonometry, no clock. Fields sum in
ascending entity key order (key as in § 2.4); `ClothSet::set_global_wind(Vec3)` adds a global term. Wind speed is clamped to 60 m/s.

`WindModel` per cloth, for a sim triangle with area `A`, normal `n`, triangle velocity `v_t`, wind `w`, relative
velocity `v_r = w - v_t`, `v_n = dot(v_r, n)`:

- `Aerodynamic { drag, lift }`: drag `0.5 * rho * A * drag * |v_n| * v_n * n` plus lift `0.5 * rho * A * lift * |v_n|
  * t` (`t` = unit tangential part of `v_r`), split equally among the three vertices (decision: equal thirds;
  angle-weighted splitting is a follow-up). Both faces respond.
- `Push { gain }`: acceleration `w * gain` on every free particle, independent of orientation; one cheap pass, used
  by far LODs.

### 2.8 Soft bodies

`cloth::soft` reuses the particle store, substeps, colliders, snapshots, LOD and digest. `SoftSim` model per asset:

| Model | Input | Constraints | Use |
|---|---|---|---|
| `Pressure` | closed triangle mesh | edges + one XPBD volume constraint `C = V - k * V0` (`k` = `pressure`, default 1; `V` = sum of signed tetrahedra to the centroid) | balls, inflated props |
| `Tetra` | tetrahedral mesh | per-tet volume `C = V_t - V_t0` plus edge distances, separate compliances | rubber, flesh-like props |
| `ShapeMatch` | point set + clusters | per cluster, goals from the best-fit rotation (polar decomposition of the covariance), pulled by `stiffness` in `[0, 1]`; optional linear (affine) blend `beta` and plasticity | jelly, stylized squish |

- **Volume constraints** use XPBD with `volume_compliance` (0 = incompressible); the gradient for vertex `i` is the
  sum over its faces of `(x_j x x_k) / 6`. `V0` comes from the rest mesh; `pressure` is live and clamped to
  `[0.05, 8]`.
- **Shape matching** is applied after integration (`x_i += stiffness * (g_i - x_i)`), then velocities are derived.
  Plasticity: when `||A - R||` exceeds `yield`, the rest shape moves toward the current shape at `creep`, capped by
  `max_plastic`. The polar decomposition uses a fixed iteration count (deterministic instruction sequence).
  As built (ADR-9070): `SoftSolver::set_plasticity(Some(Plasticity { yield_threshold, creep, max }))`; per substep
  `S = sym(Rᵀ A)`, past `‖S - I‖_F > yield` the plastic map `S_p <- (I + min(h·creep, 1)(S - I)) S_p` (`creep` per
  second), unit determinant through the deterministic cube root, `‖S_p - I‖_F <= max`, rest offsets `S_p q0`. Runtime
  and the `.soft.ron` source (v2, ADR-10405): optional `plasticity` (`yield_threshold`, `creep`, `max`) on a shape-match model, read by the cook. A pressure or tetra model that names it is refused. Cooked `.soft.bin` stays v1 and does not carry plasticity.
- **Pose attachment** (flesh on a skeleton): the `reach` and `pose_pull` maps apply with the skinned rest vertex as
  target. Render vertices bind to tets by barycentric coordinates; surface-only models bind like cloth.
- **Tet generation** is a desktop authoring tool in `regia_asset_pipeline`: voxelize the closed surface at a chosen
  cell size, keep interior cells, split each cube into 5 tets with alternating parity so faces conform, bind each
  surface vertex to its containing tet. It reports tet count and the minimum volume ratio and refuses open meshes
  (`soft_not_closed`). Better meshing is a follow-up.
- Inverted tets at runtime are allowed (XPBD recovers) and counted (`inverted_tets`); an inverted rest tet fails
  load (`soft_inverted_rest`). Soft bodies collide with snapshots, proxies and optionally themselves (`Spheres`).

### 2.9 States and LOD

| State | Entered when | Behavior | Leaves to |
|---|---|---|---|
| `Inactive` | asset not built, or LOD off and fade done | no simulation; output = pose | `Settling` on activate |
| `Settling` | created, teleport, reset, wake from LOD off | particles at pose, zero velocity; `settle_steps` (8) at double damping; blend ramps in over `blend_in_steps` (30) | `Running` |
| `Running` | settling done | normal | `Fading`, `Paused`, `Settling` |
| `Fading` | LOD off requested | blend ramps to 0 over `blend_out_steps` (20) while simulating | `Inactive` |
| `Paused` | not shown, or paused by an agent. Shown reads the sim entity's `InheritedVisibility` when that component is present (a visible sim does not consult its section); otherwise the section's `InheritedVisibility`. Missing visibility counts as shown. `ViewVisibility` is not written (ADR-2083) | no stepping, state kept | `Running`, or `Settling` after `resume_reset_steps` (600) |

**Distance LOD.** `lod_distances: [d1, d2, d_off]` per `ClothSim`, with 10 % hysteresis (leave a level only past
`d * 1.1` outward or `d * 0.9` inward). The viewer is the camera with the lowest `Camera::order`; an `order` tie
resolves to the earliest-spawned camera (`regia_ecs::spawn_order`, ADR-1347), never the lowest entity id:

| Level | Substeps | Iterations | Self-collision | Wind |
|---|---|---|---|---|
| 0 | authored | authored | authored | authored |
| 1 | half (min 2) | 1 | one step down (`VertexTriangle` -> `Spheres` -> `Off`) | `Push` |
| 2 | quarter (min 2) | 1 | `Off` | `Push`; coarser sim mesh if the asset has one |
| off | none | | | fade to pose, then `Inactive` |

**Sim-mesh LODs** (optional) are separate sim meshes with their own render binding. Decision (ADR-1585): LOD 0 is the
only authored source: every other LOD takes LOD 0's parameters unless it overrides a field, and its maps are
resampled from LOD 0 by nearest rest vertex (ties by lower index). Switching sim-mesh LOD maps particle positions
and velocities by the same nearest-vertex rule. `ClothBudget { max_particles_per_step }` (8,192 on every target; the authoritative step must not depend on
the target OS, ADR-4764; `BUDGET_ANDROID` = 4,096 stays as a cap a host may set explicitly) ranks solvers by
(distance, spawn-arrival key) and moves the farthest down one level until the sum fits. As built (ADR-5640): a
solver counts its particles at LOD 0, half at level 1 and a quarter at level 2 (their substeps are halved and
quartered, `lod::budget_cost`), so the budget bounds particle-substeps, not raw particle counts.

**Edge cases.** Zero particles or all at zero reach: the step is a no-op but the step count advances. NaN or
infinity in any input (pose targets, fields, params) is a typed error and changes nothing. A frame over
`max_steps_per_call` drops the excess (baseline); pose targets use the latest pair. A hot-reloaded asset rebuilds the
solver and enters `Settling`. A mirrored (negative-scale) root flips winding and normals in the glue. A step without a
fresh animation pose reuses the current pose.

## 3. Rust API

### 3.1 Placement and layering

`regia_physics` (Systems) holds solvers, assets, snapshot types and vertex-map operations. `regia_framework`
(Gameplay) holds the glue systems `sync_cloth_pose`, `sync_cloth_colliders`, `sync_cloth_visibility` and
`publish_cloth_mesh` (render section). `regia_agent` holds the methods. `regia_asset_pipeline` (desktop only) holds
the cooker and tet generator. No new crate edge; no new dependency.

### 3.2 Types (sketch)

```rust
pub struct PoseTarget { pub position: Vec3, pub normal: Vec3 }
pub struct PoseMaps { pub reach: Vec<f32>, pub standoff: Vec<f32>, pub pose_pull: Vec<f32>,
                      pub sim_mix: Vec<f32>, pub mass_scale: Vec<f32> }
pub enum SelfCollision { Off, Spheres { radius: f32 }, VertexTriangle { radius: f32 } }
pub enum WindModel { Push { gain: f32 }, Aerodynamic { drag: f32, lift: f32 } }
pub struct TearParams { pub strain: f32, pub max_per_step: u32 }
pub struct ClothTuning { /* pull_compliance, inertia_scale, strain_cap, tether, self_collision, wind_model, ... */ }
pub struct SnapshotShape { pub key: SpawnKey, pub kind: SnapshotKind, pub prev: Pose, pub cur: Pose, pub friction: f32 }
pub struct WorldSnapshot { /* sorted by key */ }
pub enum ClothState { Inactive, Settling, Running, Fading, Paused }

impl ClothSolver {                               // added; baseline methods unchanged
    pub fn set_pose_targets(&mut self, prev: &[PoseTarget], cur: &[PoseTarget]) -> Result<(), ClothError>;
    pub fn set_pose_maps(&mut self, maps: PoseMaps) -> Result<(), ClothError>;
    pub fn set_tuning(&mut self, tuning: ClothTuning) -> Result<(), ClothError>;
    pub fn set_blend(&mut self, blend: f32) -> Result<(), ClothError>;
    pub fn set_collider_previous(&mut self, index: usize, previous: ClothShape) -> Result<(), ClothError>;
    pub fn set_snapshot(&mut self, snap: WorldSnapshot);
    pub fn unpin(&mut self, index: usize, inv_mass: f32) -> Result<(), ClothError>;
    pub fn output(&self, out: &mut Vec<PoseTarget>);          // blended positions + normals
    pub fn reset_to_pose(&mut self);
    pub fn state(&self) -> ClothState;
}
pub struct SoftSolver { /* owns a ClothSolver particle store plus model constraints */ }
impl SoftSolver { pub fn volume(&self) -> f32; pub fn rest_volume(&self) -> f32;
                  pub fn set_pressure(&mut self, k: f32) -> Result<(), ClothError>; }
```

Messages: `ClothTorn`, `ClothStateChanged { entity, from, to }`, `ClothTeleported { entity }`. `ClothPlugin`
(baseline) adds the asset loaders, `SoftPlugin`, and registers `WindField`, `ClothSim`, `ClothBodyProxy`, `SoftSim`
for reflection and serde; runtime-only data (pose targets, grids, snapshots) is `#[reflect(ignore)]`. As built
(ADR-2083, ADR-5640): the glue writes `ClothTear { entity, constraint, step }` (the solver's `ClothTorn
{ constraint, step }` has no solver name; the entity identifies the instance); there is no separate `SoftPlugin`
(`ClothPlugin` steps the `SoftSet`, and `regia_framework`'s `ClothGluePlugin` adds the soft-body glue); the level
data `ClothSimSource` and `SoftSimSource` are the reflected components (they build `ClothSim` / `SoftSim`, which
hold an `Arc` of the cooked asset and are not reflected), with `ClothBodyProxy` and `WindField`.

Schedule in `FixedUpdate`, every edge explicit (`before`/`after`, no reliance on ambiguity, docs/04): rigid step ->
`sync_cloth_colliders` -> snapshot -> `sync_cloth_pose` -> wind gather -> cloth and soft step (solvers in insertion
order; `ClothPlugin` inserts its `ClothSet` with parallel stepping on, and leaves a set the app already inserted
alone) -> `ClothOutput` swap. `publish_cloth_mesh` runs in
`PostUpdate` and interpolates `ClothOutput` by the fixed-step overstep.

### 3.3 Errors

New `ClothError` variants with `code()`: `cloth_pose_size_mismatch`, `cloth_bad_blend`, `cloth_bad_param`,
`cloth_asset_invalid`, `cloth_map_size_mismatch`, `cloth_unsupported_version`, `cloth_snapshot_too_large`,
`soft_not_closed`, `soft_inverted_rest`, `soft_bad_cluster`. A rejected call changes nothing.

### 3.4 Vertex-map edits

Map editing is a data API in `cloth::maps`, shared by the editor's paint mode and the agent, so every edit is
reproducible without a GUI. `apply_map_edit(asset: &mut ClothAsset, lod: 0, map: MapName, edit: MapEdit)` with:

- `Set { vertices: Vec<(u32, f32)> }`: explicit values.
- `Sphere { center: Vec3, radius, value, falloff: Linear | Smooth | Hard, strength }`: blend toward `value` for
  vertices within `radius` of `center` on the rest pose (the editor's brush issues these along a stroke).
- `Relax { iterations, strength }`: each vertex moves toward the mean of its edge neighbors (Laplacian smoothing).
- `Ramp { from: u32, to: u32, a, b }`: values from `a` at vertex `from` to `b` at vertex `to`, by projection onto the
  rest-pose segment between them, clamped.
- `Flood { seed: u32, tolerance, value }`: the edge-connected region whose values are within `tolerance` of the seed's.
- `FromVertexColor { channel: R | G | B | A, low, high }`: map a render-mesh color channel (nearest sim vertex) to
  `[low, high]`.

`transfer_maps(from: &ClothAsset, to: &mut ClothAsset)` copies maps between sim meshes: by index when the topology
matches, else by nearest rest vertex. Edits mark the asset dirty and the source `.cloth.ron` is rewritten
canonically on save.

## 4. Files and formats

All formats start at `format_version: 1` and are registered with `cargo xtask check-formats` as `cloth`, `soft`,
`cooked-cloth`, `cooked-soft` (the maintainers run `cargo xtask check-formats --update` and `cargo xtask manual`).
`.soft.ron` is v2 since ADR-10405 (plasticity on a shape-match model). Cooked `.soft.bin` stays payload v1 and does not store plasticity. Frozen
rule (spec 12 § 4a): any change of meaning or layout bumps the version, ships a migrator and `regia upgrade-project`
support for the source formats; the loaders keep reading every older version and return
`cloth_unsupported_version` only for newer ones. Cooked files are rebuilt from source, never migrated. The formats
freeze with the v0.4.x rung.

### 4.1 `.cloth.ron`

```ron
(
  format_version: 1,
  name: "cape",
  skeleton: Some("hero.glb"),
  sim_mesh: (source: "cape_sim.glb", node: "Cape_Sim"),
  render_mesh: Some((source: "hero.glb", node: "Hero", section: 2)),
  params: (substeps: 8, pull_compliance: 0.001, wind_model: Aerodynamic(drag: 1.0, lift: 0.3)),
  maps: {
    "reach": Sparse(default: 0.0, entries: [(12, 0.25), (13, 0.30)]),
    "standoff": Dense([/* one value per sim vertex */]),
  },
  constraint_sets: [(name: "stretch", kind: Stretch, compliance: 0.0),
                    (name: "bend", kind: Bend, compliance: 0.01)],
  proxies: ["spine_cap", "thigh_l_cap"],
  lods: [(sim_mesh: Some("cape_sim_lod1.glb"), overrides: ())],
)
```

Maps are `Dense(Vec<f32>)` (length = sim vertex count, else `cloth_map_size_mismatch`) or `Sparse(default,
entries)`. Map names are the five of § 2.2 plus `layer`; unknown names fail load. `constraint_sets` kinds: `Stretch`,
`Shear`, `Bend`, `Tether`, `Volume`, each with a compliance and an optional per-vertex scale map. `lods` lists LOD 1
and up (LOD 0 is the top-level mesh).

### 4.2 `.soft.ron`

```ron
(format_version: 1, name: "ball",
 model: Pressure(pressure: 1.0, volume_compliance: 0.0),   // or Tetra(tets: [[u32; 4]], ...) or ShapeMatch(clusters: [[u32]], stiffness, beta, yield)
 surface: Some((source: "ball.glb", node: "Ball")), params: (substeps: 8), maps: {})
```

### 4.3 Cooked `.cloth.bin` / `.soft.bin`

Wrapped in the standard cooked header (spec 12: magic `FCKD`, `format_version`, `type_tag`, `asset_id`). Payload v1,
little-endian, 4-byte aligned:

| Block | Layout |
|---|---|
| Header | `u32 particle_count, u32 triangle_count, u32 lod_count, u32 flags` (bit 0 pose maps, bit 1 render binding, bit 2 tearable) |
| Rest positions | `f32[3]` per particle (model space) |
| Triangles | `u32[3]` per triangle |
| Constraints | runs by kind, each sorted by `(a, b)`: `u8 kind, u8 pad, u16 reserved, u32 a, u32 b, f32 rest, f32 compliance` (bend adds `u32 c, d`) |
| Maps | `f32` arrays, or `u8` quantized with a flag: `reach, standoff, pose_pull, sim_mix, mass_scale, layer` |
| Joint weights | `u8[4]` joint indices + `u8[4]` weights per particle (normalized) |
| Render binding | `u32 triangle, f32 u, f32 v, f32 d` per render vertex of the section |
| Params | canonical RON of `ClothParams` |
| LOD table | repeated blocks for LOD 1+ |

As built (ADR-2083): the payload starts with its own magic and version inside the `FCKD` wrapper, the header's third
word is the constraint count (bit 3 of `flags` marks tethers), every constraint record carries four ids (links write
`c = d = 0`), maps are `f32` only (no `u8` quantization), and the render binding adds a per-vertex UV and the render
triangle list. `docs/formats/cloth-ron.md` is the byte layout of record.

The cooker checks finite values, indices in range, distinct constraint endpoints, at most 65,535 particles per cloth.
Output depends only on the source, so cooking is byte-reproducible.

## 5. Agent surface

Registered by `regia_agent::cloth::install_cloth_methods` on the `AgentExtension`, next to the baseline method, in the
existing `physics.cloth_*` namespace. `target` is `{ entity }` or `{ name }` of a `ClothSet` solver. Without the
plugin, read methods answer `{ plugin: false }` (baseline convention) and play methods answer `F0003` with reason
`cloth_plugin_missing`. Errors: `F0003` (not found) or `F0002` (bad params) with `data.reason` one of
`cloth_not_found`, `cloth_bad_param`, `cloth_particle_out_of_range`, `cloth_step_count_too_large`,
`cloth_plugin_missing`, or a § 3.3 code.

| Method | Class | Params | Result |
|---|---|---|---|
| `physics.cloth_stats` | read | `name?` | baseline, unchanged |
| `physics.cloth_inspect` | read | `target?`, `particles?: { from, count <= 256 }` | per solver: the `cloth_stats` fields plus `state`, `blend`, `lod`, `dropped_self_pairs`, `torn`, `wind`, `max_pose_error`, `volume` / `rest_volume` (soft), `inverted_tets`, and the particle slice |
| `physics.cloth_set_params` | play | `target`, `patch` (any `ClothParams` field, `blend`, `pressure`, `lod_distances`; `plasticity` for shape matching, ADR-9070) | `{ applied, params }`; as built (ADR-5640) `lod_distances`, `gravity_override`, the three compliances (cook time, ADR-2250), `friction` and `density` are not patchable yet (refused as an unknown parameter, `cloth_bad_param`); `lod` (0-3) forces a level |
| `physics.cloth_pin` | play | `target`, `particles: [u32]` (<= 1,024) | `{ pinned }` |
| `physics.cloth_unpin` | play | `target`, `particles`, `inv_mass?` | `{ unpinned }` |
| `physics.cloth_wind` | play | `target?`, `velocity: [x, y, z]`, `gust?`, `clear?` | `{ wind }` |
| `physics.cloth_step` | play | `target?`, `count: 1..=600` | `{ steps_run, digest }` (fixed steps for that solver only, for use while paused) |
| `physics.cloth_reset` | play | `target` | `{ state }` |
| `physics.cloth_edit_map` | edit_scene | `asset`, `map`, `edit` (a § 3.4 `MapEdit` as JSON) | `{ changed }`; marks the asset dirty |

Classes map to `Permission::{Read, Play, EditScene}`. Book: extend `book/agents/cloth.md` with every method, reason
and the checks below, and add `book/agents/soft-bodies.md`. `book/COVERAGE.md`: one § 2 row per new method
(`| physics.cloth_inspect | physics_cloth_inspect | [cloth](agents/cloth.md) |`, ...), § 4 rows for the four formats.

Checks an agent runs: settle (`physics.cloth_step 300`, `physics.cloth_inspect`, then `step 60` again: bounds and
`max_pose_error` stable within 1 cm); determinism (`physics.cloth_reset`, `step N`, record `digest`, repeat,
compare); wind (`physics.cloth_wind`, `step`, `play.expect` bounds shift downwind); screenshots at blend 0 and 1;
for a ball, `volume / rest_volume` near `pressure`; `play.wait_until` on `state == "running"`.

## 6. Editor surface

A cloth inspector (params, starting-point picker, LOD distances, self-collision mode, blend slider) and a paint mode
on the sim mesh that issues § 3.4 edits (map picker, color ramp in meters, simulate-preview toggle). Proxies and
snapshot shapes draw as gizmos (group `cloth`, off by default), with `reach` spheres and `standoff` planes for
selected vertices. The editor holds no data that is not in the `.cloth.ron`; `physics.cloth_edit_map` is the
headless equivalent.

Built (ADR-2884): `regia_editor::cloth_panel`, agent `editor.cloth_panel_state`, `editor.cloth_panel_edit` and
`editor.cloth_paint_stroke`; paint runs `regia_agent::cloth::edit_cloth_map`, the core of `physics.cloth_edit_map`.
Blend and LOD distances are instance fields (`ClothSimSource`), edited through the editor's undo stack, not the file.
`ClothParams::wind_scale` (default 1, optional) scales the scene wind (spec 99 § 3.3) per cloth.

## 7. Determinism

- Fixed steps and substeps only; the per-solver step counter and gust seeds are the only time inputs.
- Order: solvers in insertion order; constraints in cooked order; particles by index; snapshot shapes by `key`; wind
  fields by entity key; tears by constraint index; self pairs by `(i, j)`. Parallelism is across solvers only (each
  solver single-threaded), so results do not depend on thread count. Built as `ClothSet::set_parallel` (ADR-2425):
  one solver per task, step counts reduced in insertion order; bit-identical to serial stepping.
- Bit-exact for the same build, platform and inputs. Across platforms (x86-64 vs aarch64, different fused
  multiply-add contraction) tolerance-based: positions within `1e-3 * rest edge length` after 600 steps for the
  standard tests; digests are not compared across platforms.
- `state_digest` keeps the baseline fields and adds blend, state, pose targets, the torn-edge bitmap, a canonical
  encoding of the tuning, and (soft) `pressure`. A digest version is part of the seed; a known-answer test pins it.
- No `sin`/`cos` in stepping; the polar decomposition uses a fixed iteration count.

## 8. Tests and acceptance

Unit and integration tests without a GPU; fixed steps and counters only, no wall-clock asserts; cooked files and
fixtures in `regia_test_utils::unique_temp_dir`.

1. **Hanging cloth settles.** 16 x 16 grid, top row pinned, stretch compliance 0, 8 substeps, damping 0.5: after 600
   steps kinetic energy < `1e-6` of the potential energy released and the height within 2 % of `rows * spacing`;
   total mechanical energy never rises more than 1 % after step 10.
2. **Two pinned corners.** Pinned particles never move (bit-exact); the shape is mirror-symmetric within `1e-4` m;
   the lowest particle is at the bottom middle.
3. **Pressure ball.** Icosphere (subdivision 3), gravity 0, `volume_compliance 0`: after 600 steps `volume /
   rest_volume` within 2 % of 1.5 for `pressure 1.5`, 0.5 % of 1.0 for 1.0, 3 % of 0.5 for 0.5; resting on a plane
   under gravity within 5 % of `pressure`, with per-step center-of-mass motion < `1e-5`.
4. **Tet cube.** 4 x 4 x 4 tet block, `volume_compliance 0`, squeezed 30 % by a moving collider: total tet volume within
   5 % of rest; released, back within 2 % of its rest bounds.
5. **Shape matching.** A point set rotated by a known rotation, `stiffness 1`, no forces: the extracted rotation
   matches within `1e-4`; with no gravity the center of mass moves < `1e-5` m over 100 steps.
6. **Reach and standoff.** A pose-bound grid with `reach 0.05` under strong gravity stays within `0.05 + 1e-5` of
   its targets every step; `standoff 0` keeps every particle within `1e-4` in front of its target plane; `reach 0`
   equals the target bit-exactly.
7. **Blend.** Blend 0 equals the pose bit-for-bit; blend 1 with `sim_mix 1` equals the simulation; 0.5 gives the
   midpoint.
8. **Teleport.** A root jump over `teleport_distance` snaps to targets, zeroes velocity, enters `Settling`; the next 8
   steps keep every particle within `reach`.
9. **Self-collision.** A folded sheet: with `Spheres` the minimum non-excluded pair distance is `>= 2r - 1e-4` after
   settling; with `Off` some pair is closer than `r` (control); with `VertexTriangle` (built, ADR-2425,
   `tests/cloth_extras.rs`) no particle crosses to the
   other side of a triangle; `dropped_self_pairs == 0` on the fixture.
10. **Wind.** A free plate, gravity 0, `Aerodynamic { drag: 1, lift: 0 }`, 10 m/s along its normal: initial
    acceleration `0.5 * rho * A * 100 / m` within 1 %; parallel to the wind < 1 % of that; `Push` gives the same
    acceleration for any orientation; gusts for the same `(seed, step)` are identical across runs.
11. **Snapshots.** Cloth dropped on a rigid box ends outside it (`>= thickness - 1e-4`); permuted collider insertion
    gives the same digest; a moving sphere pushes the cloth and friction uses its velocity; terrain triangles cap at
    `snapshot_triangles_max`; a layer the cloth does not collide with is ignored.
12. **Tearing.** A 10 x 10 grid pulled with `strain 1.5` cuts the fixture's known edges in ascending order and honors
    `max_per_step`; without `tear` nothing is cut.
13. **LOD.** Levels change only past hysteresis; off fades over `blend_out_steps` then `Inactive`; active particles
    never exceed `ClothBudget`; LOD 1 maps equal LOD 0 maps resampled by nearest vertex.
14. **Map edits.** Each `MapEdit` on a fixture gives an expected array (stored in the test); `transfer_maps` by index
    and by nearest vertex; an edit through `physics.cloth_edit_map` and the same edit through the API give equal
    assets.
15. **Formats.** `.cloth.ron` -> cook -> load keeps particles, constraints and maps; a checked-in v1 `.cloth.bin`
    fixture loads; a newer version gives `cloth_unsupported_version`; cooking twice is byte-identical.
16. **Determinism.** Two runs with scripted inputs give equal digests every 50 steps; four solvers in parallel vs serial
    give equal digests; the known-answer digest for test 1 is pinned (re-pinned only with a stated reason).
17. **Agent.** In `regia_agent` tests: `physics.cloth_inspect` shape and bounds; `physics.cloth_step` count limits and
    the same digest as manual stepping; pin/unpin change `pinned`; wind moves bounds; unknown target gives
    `F0003`/`cloth_not_found`; no plugin gives `{ plugin: false }` / `cloth_plugin_missing`; `cargo xtask
    agent-coverage` passes.
18. **Zero allocation.** A counting allocator sees no heap allocation per step after warm-up (cloth and soft).
19. **Lead TODO (GPU or device):** a screenshot test of a caped character at blend 0 and 1 (golden images are blessed by
    the lead only); an Android run of test 1 and a character cape for 600 steps with no dropped steps at 60 Hz.

## 9. Platform notes

- **Linux, Windows:** CPU solver; identical results per build and platform; parallel across solvers on the task pool.
- **Android aarch64:** same code; `ClothBudget` 8,192 like every other target (ADR-4764) and LOD 0 default substeps 4 on this target; no heap allocation
  while stepping (per-solver arenas); no 64-bit atomics needed; velocities below `1e-12` are clamped to 0 (avoids
  denormals). Surface loss does not affect cloth; an app pause counts as `Paused`.
- **macOS** (a shipping platform, ADR-8821; `crates/regia_platform/src/platform/macos.rs`): same as Linux.
- **Dependencies:** none. The task pool is already pinned (`bevy_tasks`); the voxel tet method needs no crate.

## 10. Budgets

Throughput targets for one fixed step at 4 substeps, 1 iteration, grid topology, one collider, no self-collision,
measured by the lead with the tracing spans on the min-spec machines (`docs/06-testing-and-ci.md` § 8); they are
estimates until measured and are never asserted in unit tests:

| Case | Desktop min-spec | Android aarch64 (big core) |
|---|---|---|
| Cloth step | >= 2,000 particles/ms | >= 1,200 particles/ms |
| + `Spheres` self-collision | >= 800 particles/ms | >= 450 particles/ms |
| + `VertexTriangle` self-collision | >= 300 particles/ms | >= 180 particles/ms |
| Pose sync (CPU skin of the sim mesh, 4 influences) | >= 20,000 vertices/ms | >= 10,000 vertices/ms |
| `Tetra` soft body | >= 300 tets/ms | >= 180 tets/ms |
| `Pressure` / `ShapeMatch` | >= 1,500 / 1,000 particles/ms | half |

Frame budget (60 Hz, up to 2 fixed steps in a late frame): all cloth and soft bodies <= 1.0 ms mean and <= 2.0 ms
worst at the default `ClothBudget` with LOD on, plus the section mesh upload (§ 2.2) <= 0.1 ms per 5,000 render
vertices. Memory: <= 96 bytes per particle and <= 40 per constraint; <= 2 MB for a 5,000-particle cloth with snapshot
and grid. Tracing spans: `cloth_step`, `cloth_pose_sync`, `cloth_snapshot`, `cloth_wind`, `cloth_pose_constraints`,
`cloth_self_collide`, `cloth_collide`, `cloth_soft_step`, `cloth_lod`, `cloth_publish_mesh`.

## 11. Learned GPU cloth (v0.9.6, ADR-15602, ADR-15607)

### 11.1 Scope, placement and layering

This section lifts the § 1 exclusion for **learned GPU cloth** for character clothing only; baked cloth and
point-cache playback stay out of scope (§ 13). The solver ports the **NeDO** (Neural Deformable Optimizer,
Apache-2.0) iterative incremental-potential architecture and Newton's **Divide-and-Truncate (DAT)** (Apache-2.0)
collision truncation to portable **WGSL** compute shaders running across every Regia GPU backend.

**Crate placement and layering (`docs/02-architecture.md` § 1):**

| Layer | Crate / module | Responsibility |
|---|---|---|
| Layer 2 (Systems) | `regia_physics::cloth::garment` | Runtime types and loaders for `.garment.ron`, `.garment.bin` and `.clothnet.bin` ([garment.md](../formats/garment.md)); pure Rust, zero GPU dependency, builds on every target including `server`. |
| Layer 2 (Systems) | `regia_physics::cloth::learned` | Behind optional Cargo feature `cloth-gpu = ["dep:wgpu", "dep:bytemuck"]` on `regia_physics` (same precedent as `regia_fluid/gpu`): CPU `f64` reference energies/gradients/network (always compiled for tests without a GPU), WGSL shaders under `crates/regia_physics/src/cloth/learned/shaders/*.wgsl` (`kebab-case.wgsl`), GPU compute pipeline, LBVH broad phase, DAT truncation, NaN guard and `LearnedClothSolver`. Enabled by `regia/client`; OFF in `--no-default-features --features server` so `check-server-build` stays GPU-free. |
| Layer 3 (Gameplay) | `regia_framework::cloth` | `GarmentSim`, `GarmentSimSource`, `LearnedClothBudget`, `ClothFallbackChanged`, skeleton and ragdoll drive (`sync_garment_pose`), 3-tier fallback controller, and GPU/CPU render-section mesh publication. |
| Layer 3 (Gameplay) | `regia_agent::cloth` | Extensions to `physics.cloth_inspect`, `physics.cloth_set_params`, and new `physics.cloth_set_budget` (§ 11.11). |
| Layer 5 (Pipeline) | `regia_asset_pipeline::garment_cook` | Desktop-only cooker from `.garment.ron` + glTF to `.garment.bin` (2D pattern rest-shape `D_m`, rest dihedrals, 2-ring CSR exclusion tables, XPBD fallback LOD constraints, render bindings). |
| Layer 5 (Pipeline) | `regia_asset_pipeline::cloth_train` | Desktop-only unsupervised training tool (§ 11.10); never a runtime dependency; zero ML framework dependency. |
| Layer 6 (Tools) | `regia_cli` (`regia cloth train`) | CLI entry point driving `cloth_train` on a desktop GPU or CPU reference. |
| Layer 6 (Tools) | `regia_editor::cloth_panel` | Opens `.garment.ron` alongside `.cloth.ron`/`.soft.ron`, adds solver choice, model selector, garment map paint and live preview (§ 11.12). |

No new third-party crates are added. Every WGSL file uses `kebab-case.wgsl` and passes `naga` validation
(`cargo xtask check-shaders`). Items marked **(assumed)** below close gaps from upstream files that were not read
during specification (see § 11.14) and are pinned here as Regia's canonical contract shared by all eight build changes.

### 11.2 Solver loop

Each `LearnedClothSolver` steps a multi-layer garment with `N` vertices (`1 <= N <= 65,535`) at substep size `dt`
(default `dt = 1/300 s`; at 60 Hz a frame runs `substeps = 5` substeps of `1/300 s`, or fewer substeps with larger
`dt` down to `1/120 s` on lower-tier LODs as authored in `.garment.ron`). Substeps per rendered frame are clamped
by `max_substeps_per_frame` (default `10`).

At the start of each substep `s`:

1. **Pose & proxy interpolation:** linearly interpolate skinned pose targets `t_i(s)` (for pinned and soft-attached
   vertices), body-proxy transforms and (if present) body collision mesh vertices between previous and current fixed
   step.
2. **Inertial prediction:** for each vertex `i`, `x_start[i] = x[i]`,
   `x_inertial[i] = x[i] + dt * v[i]` (with root-inertia displacement applied when `inertia_scale < 1.0`, matching
   § 2.2), and lagged aerodynamic/push wind force `f_wind[i]` evaluated from `x_start`, `v` and scene/field wind
   (§ 2.7). Pinned vertices (`pin[i] == 1`) snap immediately: `x[i] = t_i(s)`.
3. **Reference snapshot & broad phase:** set `x_ref = x`, build or refit the LBVH (§ 11.5) and extract candidate
   VT/EE pairs within `query_radius` (`0.02 m`).
4. **History init (assumed):** zero per-vertex `prev_grad[i] = (0, 0, 0)` and `prev_update[i] = (0, 0, 0)`, and
   initialize global per-axis `log_scale = model.log_scale_init` (stored in `.clothnet.bin`, default
   `[ln(1e-3); 3] ≈ [-6.9078; 3]`, clamped to `[-20.0, log_scale_cap]`).

Then run `K` iterations (`k = 0..K`, **no line search**), where `K` is the active iteration budget
(`1 <= min_iterations <= K <= max_iterations <= 30`; defaults: `max_iterations = 10` for hero garments,
`min_iterations = 5`, upstream default `30`, demos `5..=20`):

1. **Gradient:** clear the `Q31.32` dual-`atomic<u32>` vertex gradient buffer and error flags, then dispatch the
   energy-gradient kernels (§ 11.3: inertia + gravity + wind + soft attach, stretch triangles, dihedral hinges,
   stitches, optional Stable Neo-Hookean tets, analytical body-proxy contact/friction, body-mesh VT/EE
   contact/friction, and cloth-cloth VT/EE contact/friction). Resolve fixed-point sums to `g[i]: vec3<f32>`. Zero
   `g[i]` where `pin[i] == 1`. Record `residual = rms(g_free)` on the final iteration.
2. **Network:** run `LearnedOptimizer` (§ 11.4) on `(g, prev_grad, prev_update, log_scale)` to produce per-vertex
   `direction[i]` in `(-1, 1)^3` and global per-axis `increment` in `(-3, 1)^3`. Update:
   - `log_scale_cap = ln(0.5 * gamma * query_radius)` (with defaults `gamma = 0.85`, `query_radius = 0.02 m`:
     `ln(0.0085) ≈ -4.7677`).
   - `log_scale[a] = clamp(prev_log_scale[a] + increment[a], -20.0, log_scale_cap)` for each axis `a in {x, y, z}`.
   - `update[i][a] = exp(log_scale[a]) * direction[i][a]`, zeroed for pinned vertices (`pin[i] == 1`).
3. **Constrain:** `proposal[i] = constrain(x[i] + update[i])`:
   - If `pin[i] == 1`: `proposal[i] = t_i(s)`.
   - If optional `reach[i]` is finite: project `proposal[i]` into the sphere of radius `reach[i]` around `t_i(s)`.
   - If optional `standoff[i]` is enabled and `||n_target[i]|| > 0`: project onto `dot(proposal[i] - t_i(s), n_target[i]) >= -standoff[i]`.
4. **DAT (ON by default for Regia characters):** when `dat == true` (§ 11.5), evaluate division planes on every
   active VT and EE pair, clip each involved vertex's step fraction `alpha[i] in [0, 1]` with positive-`f32`
   `atomicMin`, form `x_cand[i] = x[i] + alpha[i] * (proposal[i] - x[i])`, and clamp `x_cand[i]` to the ball of
   radius `R_trunc = 0.5 * gamma * query_radius` (`0.0085 m`) around `x_ref[i]` by solving the quadratic along
   `x_cand[i] - x[i]`. Set `refresh_needed = 1` if any vertex has `alpha[i] < 1.0` or
   `||x_next[i] - x_ref[i]|| >= refresh_radius`. When `dat == false`, `x_next = proposal`.
5. **Accept:** check atomic `FLAG_NON_FINITE | FLAG_EXPLOSION` (§ 11.6). If clean:
   - `x[i] = x_next[i]`.
   - Carry history to iteration `k + 1`: `prev_grad[i] = g[i]`, `prev_update[i] = update[i]` (masked by pins; note
     that carrying pre-DAT `update` matches upstream `solver.py`, while `x` advances by post-DAT `x_next`;
     training and inference use the same convention), `prev_log_scale = log_scale`.
   - If `refresh_needed == 1` and `k + 1 < K`, set `x_ref = x`, refit/rebuild the LBVH and refresh the VT/EE
     candidate lists before iteration `k + 1`.

After iteration `K - 1`, update velocities `v[i] = ((x[i] - x_start[i]) / dt) * exp(-damping * dt)` (zero for
pinned vertices; velocities with `||v[i]|| < 1e-12` clamped to zero to avoid denormals), and increment `steps`.

### 11.3 Incremental-potential energies and analytic gradients

Total incremental potential minimized per substep:

`E_total(x) = E_inertia + E_gravity + E_wind + E_stretch + E_bend + E_stitch + E_attach + E_tet + E_body_contact + E_cloth_contact`

Every term has an exact analytic gradient in WGSL (`f32` math, accumulated into `Q31.32` dual-`atomic<u32>` vertex
gradients) and an identical **CPU `f64` reference** (`regia_physics::cloth::learned::ref_energy`) verified against
central finite differences (`h = 1e-6`, relative error `< 1e-5`).

- **Vertex mass:** `m_i = max(vertex_area_i * density_i, 1e-6)`, where `vertex_area_i = (1/3) * sum_{t incident i} A_t`
  using rest triangle areas `A_t` (from 2D pattern or 3D rest mesh) and per-vertex `density_i` (default `0.2 kg/m²`).
- **Inertia:** `E_inertia = sum_i 0.5 * m_i * ||x_i - x_inertial_i||^2 / dt^2`;
  `∇_{x_i} E_inertia = (m_i / dt^2) * (x_i - x_inertial_i)`.
- **Gravity:** `E_gravity = sum_i (-m_i * dot(g_vec, x_i))` (with default `g_vec = (0, -9.81, 0)` this is
  `+9.81 * m_i * y_i`); `∇_{x_i} E_gravity = -m_i * g_vec`.
- **Wind:** lagged nodal aerodynamic/push force `f_wind_i` from § 2.7 (`wind_scale` applied):
  `E_wind = sum_i (-dot(f_wind_i, x_i))`; `∇_{x_i} E_wind = -f_wind_i`.
- **Stretch (per triangle `(i, j, k)` from NeDO `energy/kernels.py`):**
  Let `D_m = [[dm00, dm01], [dm10, dm11]]` be the cooked 2×2 inverse rest-shape matrix (from 2D UV pattern or 3D
  rest triangle orthonormal frame) and `A_t > 0` the rest area. Material scalars per triangle are the mean of its
  three vertices' maps: `mu = tri_ke` (default `10.0`), `bulk = tri_ka + tri_ke` (default `tri_ka = 20.0`, so
  `bulk = 30.0`).
  - Current edges: `a = x_j - x_i`, `b = x_k - x_i`.
  - Deformation gradient columns: `f_0 = a * dm00 + b * dm10`, `f_1 = a * dm01 + b * dm11`.
  - Invariants: `c = f_0 × f_1`, `det = dot(c, c)`, `J = sqrt(max(det, 1e-20))`, `I = dot(f_0, f_0) + dot(f_1, f_1)`.
  - Energy density `psi`:
    - If `det >= 1e-20`:
      `psi = 0.5 * mu * (I - 2.0 * J) + 0.5 * bulk * (J - 1.0)^2`.
    - If `det < 1e-20` (linear `C^1` extension below `det_0 = 1e-20`, `J_0 = 1e-10`):
      `slope = (bulk * (1e-10 - 1.0) - mu) / 2e-10`,
      `psi = 0.5 * mu * (I - 2e-10) + 0.5 * bulk * (1e-10 - 1.0)^2 + slope * (det - 1e-20)`.
  - `E_stretch = A_t * psi`.
  - Analytic gradient w.r.t. `(f_0, f_1)`:
    let `dpsi_ddet = (bulk * (J - 1.0) - mu) / (2.0 * J)` if `det >= 1e-20` else `slope`;
    `g_f0 = A_t * (mu * f_0 + 2.0 * dpsi_ddet * (f_1 × c))`,
    `g_f1 = A_t * (mu * f_1 + 2.0 * dpsi_ddet * (c × f_0))`;
    then `g_j = g_f0 * dm00 + g_f1 * dm01`, `g_k = g_f0 * dm10 + g_f1 * dm11`, `g_i = -(g_j + g_k)`.
- **Bending (per interior hinge `(x_0, x_1, x_2, x_3)` with Regia rest dihedral `theta_0`):**
  Shared hinge edge is `(x_2, x_3)` with opposite wing vertices `x_0, x_1` (matching NeDO `energy/kernels.py` edge
  vectors):
  - `a = x_2 - x_0`, `b = x_3 - x_0`, `c = x_3 - x_1`, `d = x_2 - x_1`, `e = x_3 - x_2`, `L = ||e||`.
  - Face normals: `n_1 = a × b`, `n_2 = c × d`.
  - Skip hinge (contribute `0` energy and `0` gradient) if `L < 1e-6`, `||n_1|| < 1e-6`, `||n_2|| < 1e-6`, or any of
    `||a||, ||b||, ||c||, ||d|| < 1e-6`.
  - Signed dihedral angle: `theta = atan2(dot(n_1 × n_2, e) / L, dot(n_1, n_2))` in `(-pi, pi]`.
  - **Rest dihedral offset (Regia extension):** upstream assumes flat rest (`theta_0 = 0`). Each cooked hinge stores
    `rest_angle = theta_0 in (-pi, pi]` (from 3D rest pose or authored crease; `0.0` for flat patterns). Compute
    wrapped residual `delta_theta = atan2(sin(theta - theta_0), cos(theta - theta_0))`.
  - `E_bend = 0.5 * edge_ke * L_rest * delta_theta^2`, where `edge_ke` is the mean of the hinge vertices' `edge_ke`
    map (default `1e-3`) and `L_rest` is the cooked rest length of edge `(x_2, x_3)`.
  - Analytic gradient: `dE_dtheta = edge_ke * L_rest * delta_theta`, chained through the exact Bridson / Grinspun
    dihedral-angle derivatives for `theta = atan2(dot(n_1 × n_2, e) / L, dot(n_1, n_2))`:
    - `∇_{x_0} theta = -(L / ||n_1||^2) * n_1`
    - `∇_{x_1} theta = -(L / ||n_2||^2) * n_2`
    - `∇_{x_2} theta = (dot(b, e) / (L * ||n_1||^2)) * n_1 + (dot(c, e) / (L * ||n_2||^2)) * n_2`
    - `∇_{x_3} theta = -(dot(a, e) / (L * ||n_1||^2)) * n_1 - (dot(d, e) / (L * ||n_2||^2)) * n_2`
    (since `b - a = c - d = e`, the four gradients sum identically to zero, so rigid motion produces zero net force).
- **Stitch energy (assumed from unread `energy/stitch.py`):**
  For each non-welded stitch pair `(u, v)` with cooked `rest_length >= 0` and `stiffness` (default `1000.0`):
  - If `rest_length == 0`: `E_stitch = 0.5 * stiffness * ||x_u - x_v||^2`; `g_u = stiffness * (x_u - x_v)`,
    `g_v = -g_u`.
  - If `rest_length > 0`: `d = ||x_u - x_v||`; for `d > 1e-7`,
    `E_stitch = 0.5 * stiffness * (d - rest_length)^2`, `g_u = stiffness * (d - rest_length) * (x_u - x_v) / d`,
    `g_v = -g_u` (and `0` gradient at `d <= 1e-7`).
- **Soft pose attachment energy (`attach` map):**
  For vertices with `pin[i] == 0` and `attach[i] > 0`:
  `E_attach = 0.5 * attach_stiffness * attach[i] * ||x_i - t_i(s)||^2` (default `attach_stiffness = 500.0`),
  `g_i = attach_stiffness * attach[i] * (x_i - t_i(s))`.
- **Volumetric parts (optional Stable Neo-Hookean tetrahedra, Smith et al. 2018):**
  For optional thick trims/pads/buckles attached to a garment (demo default `E = 100 kPa`, `nu = 0.45`):
  `mu = E / (2 * (1 + nu))`, `lambda = E * nu / ((1 + nu) * (1 - 2 * nu))`, `alpha = 1 + mu / lambda`;
  `F = [x_1 - x_0, x_2 - x_0, x_3 - x_0] * D_m_tet`, `I_C = ||F||_F^2`, `J = det(F)`;
  `E_tet = V_0 * (0.5 * mu * (I_C - 3.0) + 0.5 * lambda * (J - alpha)^2 - 0.5 * mu^2 / lambda)`.
- **Contact potential and smooth Coulomb friction (assumed from unread `energy/contact.py`):**
  For every active contact pair (vertex against analytical body proxy, vertex against body/cloth triangle VT, or
  cloth edge against body/cloth edge EE) with closest-point separation `d >= 0`, unit separating normal `n_hat`,
  and effective contact distance `d_hat` (`contact_radius_a + contact_radius_b`, default `0.002 + 0.002 = 0.004 m`,
  plus `layer_gap` for distinct garment layers):
  - **Normal penalty (quadratic one-sided, `C^1` at `d = d_hat`, tolerates initial proxy overlap):**
    For `d < d_hat`: `E_c = 0.5 * k_contact * (d_hat - d)^2` (default `k_contact = 1000.0`),
    `f_n = k_contact * (d_hat - d)`, normal gradient `-f_n * n_hat` distributed to the pair's vertices using the
    closest-point barycentric weights `(1, -w_0, -w_1, -w_2)` for VT or `(1 - s, s, -(1 - t), -t)` for EE.
  - **Tangential friction (Li et al. 2020 IPC `C^1` mollifier, lagged `n_hat` and `f_n` from iteration start):**
    Let `u_t = (I - n_hat n_hat^T) * ((x_a - x_a_start) - (x_b - x_b_start))` be the relative tangential
    displacement over the substep, `y = ||u_t||`, `mu_f = 0.5 * (friction_a + friction_b)` (default `0.6`), and
    `eps_v = friction_eps * dt` (default `friction_eps = 0.01 m/s`):
    - If `y < eps_v`: `f_0(y) = y^2 / eps_v - y^3 / (3 * eps_v^2)`, `f_0'(y) / y = (2.0 - y / eps_v) / eps_v`.
    - If `y >= eps_v`: `f_0(y) = y - eps_v / 3.0`, `f_0'(y) / y = 1.0 / y`.
    - `E_fric = mu_f * f_n * f_0(y)`, gradient `mu_f * f_n * (f_0'(y) / y) * u_t` distributed with the same
      barycentric weights (no `0/0` division at `y = 0`).

### 11.4 Network architecture and fixed-point reductions

`LearnedOptimizer` has fixed shape **width 96, depth 1, exactly 113,574 float parameters** (matching upstream
`nedo/nn/network.py`). Every layer and bias is pinned:

| # | Stage | Operation | Parameters |
|---|---|---|---|
| 0 | Input preprocessing | 3 vertex vectors (`3 × 3 = 9` scalar channels per vertex, see below), `soft_clip(u) = 10 * tanh(u / 10)` | 0 |
| 1 | `input_encoder.0` | `Linear(9, 96)` + `SiLU` (`x / (1 + exp(-x))`) | `9×96 + 96 = 960` |
| 2 | `input_encoder.2` | `Linear(96, 96)` -> `x` | `96×96 + 96 = 9,312` |
| 3 | `block.norm1` | `LayerNorm(96, eps = 1e-5)` (affine `gamma, beta`) | `96 + 96 = 192` |
| 4 | `block.mean_pool` | Mean over mesh-graph neighbors (triangle edges + stitches) via fixed-point integer-atomic accumulation | 0 |
| 5 | `block.msg_proj` | `x = x + Linear(96, 96)(mean)` | `96×96 + 96 = 9,312` |
| 6 | `block.norm2` | `LayerNorm(96, eps = 1e-5)` | `96 + 96 = 192` |
| 7 | `block.mlp.0` | `Linear(96, 384)` + tanh-`GELU` (`0.5 * z * (1 + tanh(sqrt(2/pi) * (z + 0.044715 * z^3)))`) | `96×384 + 384 = 37,248` |
| 8 | `block.mlp.2` | `x = x + Linear(384, 96)(mlp_h)` | `384×96 + 96 = 36,960` |
| 9 | `output_norm` | `LayerNorm(96, eps = 1e-5)` -> `h_out` | `96 + 96 = 192` |
| 10 | `direction_head` | `Linear(96, 96)`, `SiLU`, `Linear(96, 3)` (zero-init at training start), `tanh` -> `direction[i]` | `9,312 + 291 = 9,603` |
| 11 | `scale_head` | Global mean of `h_out` over all `N` vertices (fixed-point integer-atomic) -> `Linear(96, 96)`, `SiLU`, `Linear(96, 3)` (zero weights, bias `ln(3)` at training start) -> `2 * tanh(z / 2) - 1` -> `increment` | `9,312 + 291 = 9,603` |
| | **Total** | | **113,574** |

**9-channel node input preprocessing:**

- Pinned vertices (`pin[i] == 1`) have their raw gradient, last gradient and last update zeroed.
- Free-vertex gradient RMS (**assumed** denominator `3 * max(|V_free|, 1)` and `rms_eps = 1e-8`, stored in
  `.clothnet.bin` header so training and inference match) is computed in two scale-invariant order-independent
  passes so neither small gradients (`< 1e-5`, whose squares would underflow `Q31.32`) nor large impact gradients
  (`> 1e3`, whose squares would clip) lose precision:
  1. Pass 1: find `g_max = max_{i in V_free} max(|g_x|, |g_y|, |g_z|)` using positive-`f32` `bitcast<u32>`
     `atomicMax` (if `g_max == 0.0`, return `rms = sqrt(rms_eps)` directly).
  2. Pass 2: normalize `u = g_masked[i] / g_max` (so `||u||^2 in [0.0, 3.0]`), accumulate `||u||^2` across free
     vertices using `Q31.32` dual-`atomic<u32>` (sum `<= 3 * 65,535 << 2^31`, zero overflow or underflow), and set
     `rms = sqrt(g_max * g_max * (sum_norm / (3 * max(|V_free|, 1))) + rms_eps)`.
- Per-vertex 9 scalar channels (3 `vec3`s, each component passed through `soft_clip(u) = 10 * tanh(u / 10)`):
  1. Channels `0..3`: `soft_clip(g_masked[i] / rms)`
  2. Channels `3..6`: `soft_clip(prev_grad_masked[i] / rms)`
  3. Channels `6..9`: `soft_clip(prev_update_masked[i] / exp(prev_log_scale))` (component-wise per axis).
- Note on tanh-`GELU` **(assumed)**: core WGSL has no `erf` builtin, so Regia pins the standard tanh-`GELU`
  approximation in the WGSL forward pass, the CPU `f64` reference and the training backward pass.

**Order-independent fixed-point integer-atomic reductions (`Q31.32` over dual `atomic<u32>`):**

Core WGSL (across Vulkan, DX12, Metal, GLES 3.1 compute, Android Mali and iOS) provides `atomic<u32>` and
`atomic<i32>`, **not** `atomic<i64>` or float atomics. Every parallel reduction in the solver — energy gradient
scatter-add, free-vertex gradient RMS sum, `MeanGraphBlock` neighbor mean pool (over mesh edges + stitches) and
`scale_head` global hidden-state mean pool — uses **64-bit signed two's-complement `Q31.32` fixed point** (matching
upstream's `2^32` scale) emulated with two `atomic<u32>` words `(lo, hi)`:

1. **Non-finite guard before conversion:** check `(bitcast<u32>(v) & 0x7F800000u) == 0x7F800000u` (core WGSL lacks
   `isnan`/`isinf` builtins). On a non-finite value, execute `atomicOr(&flags, FLAG_NON_FINITE)` and return without
   modifying the accumulator.
2. **Encode `f32` to signed 64-bit `Q31.32` `(val_lo: u32, val_hi: u32)`:** clamp `ax = min(abs(v), 1_048_576.0)`
   (`2^20`, allowing up to 2,047 max-magnitude terms per vertex without signed 64-bit overflow; hitting the clamp
   sets diagnostic `FLAG_ACCUM_CLAMPED` without falsely tripping `FLAG_EXPLOSION`), split `whole = floor(ax)` into
   `hi_u = u32(whole)` and fractional part `frac = ax - whole` into `f_hi = floor(frac * 65536.0)` and
   `f_lo = round((frac * 65536.0 - f_hi) * 65536.0)` to form `lo_u` with carry into `hi_u`; if `v < 0.0`, apply
   64-bit two's-complement negation `neg_lo = (~lo_u) + 1u; neg_hi = (~hi_u) + select(0u, 1u, neg_lo == 0u)`.
3. **Carry-propagating `atomicAdd`:**
   ```wgsl
   let old_lo = atomicAdd(&acc_lo, val_lo);
   let carry = select(0u, 1u, (old_lo + val_lo) < old_lo);
   atomicAdd(&acc_hi, val_hi + carry);
   ```
   Because addition modulo `2^32` and the total wraparound carry count are both invariant under arbitrary thread
   permutations, the final 64-bit `(lo, hi)` sum is **bit-identical regardless of workgroup/thread scheduling**.
4. **Decode back to `f32`:** check sign bit `hi >> 31u`, undo two's-complement if negative, reconstruct
   `f32(m_hi) + f32(m_lo >> 16u) * 2^-16 + f32(m_lo & 0xFFFFu) * 2^-32`, restore sign, and divide by vertex degree
   (neighbor mean) or `N` (global mean) in `f32`.

**Precision:** default weight storage and compute is `f32` (`113,574 × 4 = 454,296` bytes). Optional `f16` weight
storage and matrix-multiply inputs (`227,148` bytes) are enabled when the adapter exposes `wgpu::Features::SHADER_F16`
and the `.clothnet.bin` carries `f16` weights (or the runtime downcasts to `f16`); `LayerNorm`, activations,
`log_scale` updates and `Q31.32` reductions always execute in `f32` / 64-bit fixed point.

### 11.5 Broad phase, contact, friction and DAT truncation

**Broad-phase choice for `wgpu`: Karras 2012 LBVH.**

Regia uses a **GPU Linear Bounding Volume Hierarchy (LBVH)** rather than a spatial hash grid for learned cloth broad
phase:

- **Why LBVH over spatial hash:** character body collision meshes have non-uniform triangle sizes (10 cm torso
  quads next to 1 cm cuff/cloth triangles). Rasterizing large triangles into a fine `0.02 m` spatial hash causes cell
  list blowups and hash collisions. An LBVH handles heterogeneous triangle sizes in `O(N)` memory, supports cheap
  bottom-up AABB refits, and needs only core WGSL (`atomic<u32>`).
- **Construction:** compute per-primitive AABBs inflated by `0.5 * query_radius` (cloth triangles for VT, cloth edges
  for EE; separate LBVH for optional skinned body mesh triangles/edges); compute 30-bit Morton codes over the world
  bounds; sort with a deterministic GPU radix sort using primitive index as tie-breaker (identical tree topology on
  every run) and build the binary radix tree in parallel (Karras 2012). Refit the six bounds bottom-up
  independently (ADR-17444). Initialize each internal bound to an empty marker in a separate pass.
  The first child to exchange its value into that word stops. The second receives the first child's value
  from `atomicExchange`, stores the minimum or maximum and carries it up. A separate arrival counter
  cannot publish other fields across workgroups under WGSL's relaxed memory ordering.
- **Deterministic two-pass pair extraction:** to avoid nondeterministic pair dropping under fixed-capacity buffers,
  pair extraction runs two passes per broad-phase refresh:
  1. *Count pass:* one thread per query (vertex `i` for VT, edge `e` for EE) traverses the LBVH in fixed
     left-before-right order using a fixed `array<u32, 32>` stack, rejects cloth-cloth pairs within `filter_rings = 2`
     edge hops via the cooked CSR 2-ring exclusion table, and counts overlapping primitives (capped at
     `MAX_PAIRS_PER_QUERY = 64`).
  2. *Prefix sum + write pass:* exclusive prefix sum over counts yields deterministic `offsets[q]`; pass 2 writes
     pairs into `offsets[q]..offsets[q + 1]` up to the buffer cap `MAX_CONTACT_PAIRS` (default `16 * N` VT pairs and
     `16 * N` EE pairs; excess pairs increment `dropped_contact_pairs` deterministically from the tail).
- **Body collision:**
  - *Analytical body proxies* (`ClothBodyProxy` spheres and capsules synced from skeleton/ragdoll joints, interpolated
    between previous and current fixed step): tested directly per garment vertex (no LBVH needed, fast path for up
    to 64 proxies per character).
  - *Optional skinned body collision mesh* (`<= 16,384` triangles): skinned to current/previous substep pose and
    indexed by the body LBVH for VT and EE contact + DAT.

**DAT (Divide-and-Truncate, Newton / NeDO `collision/dat.py`):**

- **Enabled by default** (`dat = true`) for all Regia character garments (upstream defaults `false`).
- **Parameters:** `query_radius = 0.02 m`, `gamma = 0.85`, `truncation_radius = 0.5 * gamma * query_radius = 0.0085 m`,
  `refresh_radius = 0.8 * truncation_radius = 0.0068 m` **(assumed)**.
- **Step 1 — Per-pair division planes (assumed from unread `collision/separators.py`):**
  Initialize `vertex_alpha[v] = bitcast<u32>(1.0f32)` (`0x3F800000u`) for all vertices.
  - For each active VT pair `(p, (a, b, c))` at current state `x`: find closest point `q` on triangle `(a, b, c)` to
    `p` (Ericson Voronoi regions); separating normal `n = normalize(p - q)` (if `||p - q|| < 1e-7`, fall back to
    triangle normal oriented toward `p`'s `x_ref` side); division plane passes through `m = 0.5 * (p + q)` with
    normal `n`. Vertex `p` is constrained to `dot(x_p - m, n) >= half_pad`; triangle vertices `u in {a, b, c}` are
    constrained to `dot(x_u - m, n) <= -half_pad` (where `half_pad = 0.5 * contact_thickness`, clamped below
    `0.45 * ||p - q||` when starting closer than `contact_thickness`).
  - For each active EE pair `((a, b), (c, d))` at current state `x`: find closest points `p_1` on `ab` and `p_2` on
    `cd`; separating normal `n = normalize(p_1 - p_2)` (fallback to `(b - a) × (d - c)` oriented by `x_ref`);
    division plane passes through `m = 0.5 * (p_1 + p_2)` with normal `n`, keeping `{a, b}` on the `+n` side and
    `{c, d}` on the `-n` side.
  - For each involved free vertex `v` whose proposed point `proposal[v]` crosses its half-space
    (`s_curr > 0` and `s_next < 0`, where `s` is signed clearance to the half-space):
    `alpha = clamp(gamma * s_curr / (s_curr - s_next), 0.0, 1.0)`.
    Commit via **positive-`f32` bit-cast `atomicMin`**:
    ```wgsl
    let clamped = clamp(alpha, 0.0, 1.0); // guarantees +0.0 <= clamped <= 1.0
    atomicMin(&vertex_alpha[v], bitcast<u32>(clamped));
    ```
    IEEE-754 non-negative `f32` values preserve total order under `bitcast<u32>`, so `atomicMin` is exact and
    order-independent on every WGSL backend.
- **Step 2 — Reference-ball truncation:**
  For each vertex `v`: `a_v = bitcast<f32>(vertex_alpha[v])`, `x_cand = x[v] + a_v * (proposal[v] - x[v])`.
  Let `d_0 = x[v] - x_ref[v]` and `step = x_cand - x[v]`. If `||d_0 + step|| > truncation_radius` (`R`):
  solve `||d_0 + t * step||^2 = R^2` for the root `t in [0, 1]`:
  `A = dot(step, step)`, `B = dot(d_0, step)`, `C = dot(d_0, d_0) - R^2`;
  if `C >= 0.0` (already at or outside `R`), `t = 0.0`; else
  `t = clamp((-B + sqrt(max(B * B - A * C, 0.0))) / max(A, 1e-20), 0.0, 1.0)`.
  Set `x_next[v] = x[v] + t * step`.
- **Step 3 — Broad-phase refresh request:**
  If `a_v < 1.0` or `||x_next[v] - x_ref[v]|| >= refresh_radius`, execute `atomicOr(&refresh_flag, 1u)`.
- **Intersection counter (diagnostics and tests):**
  An on-demand compute/CPU pass tests every non-adjacent cloth triangle pair (excluding triangles that share a
  vertex or stitch vertex) via exact Möller–Trumbore triangle-triangle intersection and reports `intersections: u32`.

### 11.6 Fallback chain, per-frame GPU cap, crowd budget and NaN guard

Every character garment instance has an active `FallbackLevel`:

| Level | Name | Solver | Mesh |
|---|---|---|---|
| `0` | `LearnedGpu` | NeDO WGSL compute solver with DAT | Garment LOD 0 (or active GPU LOD) |
| `1` | `XpbdLod` | Existing deterministic CPU `ClothSolver` (§§ 2–10) | Garment's pre-cooked XPBD LOD mesh (LOD 1/2, typically 1K–4K tris) |
| `2` | `Skinned` | None (pure skinned `MeshRenderer`) | Character's skinned garment render mesh |

**Transitions and budgets:**

- **Authored preference (`GarmentSolverChoice`):** `Auto` (default: starts at `LearnedGpu` when GPU compute is
  available and within budget/distance, else `XpbdLod`, else `Skinned`), `LearnedGpu` (prefers tier 0; still obeys
  hardware capability gate and NaN guard), `Xpbd` (tier 1), `Skinned` (tier 2).
- **Capability gate:** when the `cloth-gpu` feature is disabled (dedicated server) or the `wgpu` adapter lacks
  compute shaders or `max_compute_workgroup_storage_size < 16,384` or `max_storage_buffers_per_shader_stage < 8`,
  `Auto` and `LearnedGpu` start at `XpbdLod` (`fallback_reason = "device_unsupported"`).
- **Distance rule:** beyond `learned_max_distance` (default `15.0 m`, 10 % hysteresis), `LearnedGpu` demotes to
  `XpbdLod` (`fallback_reason = "distance"`). Beyond `lod_distances[2]` (`d_off`), `XpbdLod` fades to `Skinned`
  (§ 2.9). Switching `LearnedGpu <-> XpbdLod` transfers positions and velocities by nearest rest vertex (ties to
  lower index) and runs a short blend ramp (`10` fixed steps) so transitions never pop.
- **Per-frame GPU time cap and many-character budget (`LearnedClothBudget` resource):**
  - `max_gpu_ms`: per-frame GPU compute cap summed across all `LearnedGpu` garments (defaults: `2.0 ms` desktop,
    `1.5 ms` Steam Deck, `2.5 ms` high-end mobile; `0.0 ms` disables `LearnedGpu` globally). Measured via `wgpu`
    timestamp queries when `TIMESTAMP_QUERY` is supported, otherwise an 8-frame exponential moving average of
    per-dispatch completion time (fallback cost model `tris × iters` when async timing is unavailable).
  - `max_learned_characters`: hard cap on simultaneous `LearnedGpu` characters (defaults: `8` desktop, `2` Steam
    Deck, `1` mobile high-end). Characters are ranked by `(camera_distance, SpawnKey)` so nearest characters keep
    priority deterministically.
  - **Adaptive shedding** when the 8-frame EMA GPU time exceeds `max_gpu_ms`:
    1. Reduce active `iterations` on farthest `LearnedGpu` characters in steps of 1 down to `min_iterations` (`5`).
    2. Demote farthest `LearnedGpu` characters to `XpbdLod` (`fallback_reason = "gpu_budget"`), enforcing a
       30-frame hysteresis cooldown before promoting back to `LearnedGpu`.
    3. Apply § 2.9's `ClothBudget` (`8,192` particle-substeps) across `XpbdLod` characters, demoting farthest to
       `Skinned`.

**NaN and explosion guard:**

- Upstream notes report NaNs after `11.6 s` at 5 iterations on high-energy scenes ("Breaking"). Every substep checks
  the GPU status word (`FLAG_NON_FINITE`: any NaN/Inf in positions, gradients, network activations or `log_scale`;
  `FLAG_EXPLOSION`: any vertex displacement `> 0.5 m` in one substep or edge stretch ratio `> 5.0`).
- On trigger for garment `G`:
  1. Discard `G`'s bad GPU buffer immediately; never publish non-finite positions to `MeshRenderer`.
  2. Reset `G` to its current skinned pose (`ClothState::Settling`), zero velocities, increment `nan_faults` or
     `explosion_faults`.
  3. Demote `G` one step down the fallback chain (`LearnedGpu -> XpbdLod`; if `XpbdLod` faults repeatedly, § 2.9 /
     ADR-3273 runaway guard recovers and further faults demote to `Skinned`).
  4. Emit `ClothFallbackChanged { entity, from, to, reason }` (`reason`: `"nan_guard"` or `"explosion_guard"`) and
     log one `tracing::warn!`.
  5. Other garments and characters are never affected.

**As built (ADR-16990):**

- `ClothPreview` is the solver core of the component and of tools without a world. The XPBD solver keeps the learned
  positions and velocities, so only a change of LOD needs the nearest-vertex transfer.
- An explicit `LearnedGpu` skips the distance rule and the model's training ranges; it logs
  `garment_outside_model_domain`. `Auto` demotes for both.
- More reasons: `model_unavailable`, `character_cap`, `particle_budget` and `requested`; a weight file that does not load
  reports its `clothnet_*` code.
- A garment that is not visible is not stepped and takes no budget.
- Until the contact stage is in the learned loop, a learned garment collides with nothing.

### 11.7 Skeleton drive, ragdoll drive and teleport resets

- **Skeleton drive:** `sync_garment_pose` (`regia_framework::cloth`) runs after `SkinnedMeshPlugin` updates
  `SkinPalette` and before `step_learned_cloth`. It computes current and previous fixed-step skinned pose targets
  for pinned/attached vertices, updates analytical `ClothBodyProxy` shapes, and updates the optional skinned body
  collision mesh.
- **Ragdoll drive:** `regia_framework::ragdoll` writes blended ragdoll poses into `PhysicsPoseBlend` ->
  `SkinPalette` across `Kinematic`, `Powered` and `Limp` modes. Explicit schedule order in `FixedUpdate`:
  `drive_ragdolls -> update_skin_palettes -> sync_garment_pose -> step_learned_cloth`. Body proxies follow the
  ragdoll bodies' `GlobalTransform` (with previous-step poses for swept collision and velocity friction); ragdoll
  bone capsules/spheres (`RagdollBone::shape`) may be referenced directly as collision stand-ins so limbs do not
  poke through clothing during a fall. During a `Limp -> Kinematic/Powered` get-up (`Ragdoll::recover_snap`), a
  root snap shorter than `teleport_distance` keeps continuous cloth motion rather than popping.
- **Teleport resets:** triggered by the `Teleport` component, a root jump exceeding `teleport_distance` (default
  `2.0 m`), or `physics.cloth_reset`. Immediately snaps all garment vertices to skinned pose targets, zeroes
  velocities, resets `log_scale` and iteration history, resets `x_ref`, forces an LBVH rebuild on the next substep,
  and enters `ClothState::Settling` (`SETTLE_STEPS = 8` fixed steps at double damping).

### 11.8 Cosmetic-determinism contract (ADR-15602 point 2)

Cloth simulated by the learned GPU solver is **cosmetic presentation state**:

- **Outside authoritative physics:** never included in `PhysicsWorld::state_digest` (`specs/15` § 5) and excluded
  from `docs/ci/lockstep-closure.toml`.
- **Never replicated:** never serialized by `regia_net`, never stored in rollback/re-simulation snapshots, and never
  written to match-save or `.lsreplay` streams. Each client simulates its own local copy from replicated skeleton
  and ragdoll poses.
- **Gameplay never reads it:** hits, line of sight, damage, triggers and rigid-body contacts read character
  capsules, `ClothBodyProxy` shapes and ragdoll bodies only. Two-way reaction impulses to dynamic rigid bodies are
  disabled for `LearnedGpu` garments.
- **Same-device repeatability (required):** on a given GPU, driver and binary, two fresh runs with identical
  scripted skeleton/wind inputs MUST produce bit-identical vertex positions and velocities at step `N`, verified by
  `replay_digest()` (64-bit FNV-1a over vertex positions, velocities and step counter). This is guaranteed by:
  - `Q31.32` dual-`atomic<u32>` fixed-point reductions (zero float atomics);
  - positive-`f32` bit-cast `atomicMin` in DAT;
  - deterministic LBVH Morton sort (primitive-index tie-breaker) and two-pass count-then-write pair extraction;
  - fixed workgroup sizes and fixed garment dispatch order (ascending `SpawnKey`).
- **Cross-vendor / cross-backend:** bit-exactness across GPU vendors or graphics APIs is **not** promised and **not**
  tested; cross-backend tests check physical invariants (0 intersections, finite bounds, pose tracking, fallback
  behavior).
- **Authoritative cloth:** any cloth whose positions gameplay must agree on uses the deterministic CPU XPBD solver
  (`solver: Xpbd`), which remains inside the state hash (§ 7).

### 11.9 Backend coverage and portable WGSL limits

All WGSL compute shaders adhere to **core WGSL** portability limits so one shader source compiles cleanly through
`naga` onto every target:

- **Zero extensions required** for the baseline `f32` path: no `atomic<i64>`, no float atomics, no subgroup
  ballots/shuffles, no push constants.
- **Bind-group budget:** at most **8 storage buffers per compute shader stage** (packing per-vertex state, topology
  tables and network weights into unified storage arenas) to fit Android Mali and GLES 3.1 compute limits.
- **Workgroup memory:** at most **16 KiB** (`16,384` bytes) per workgroup; fixed workgroup size **64** (`@workgroup_size(64, 1, 1)`), fitting Apple Silicon/iOS, Mali, RDNA2, NVIDIA and GLES 3.1.
- **Optional `f16` path:** compiled as a separate shader variant (`enable f16;`) selected at pipeline creation only
  when `device.features().contains(wgpu::Features::SHADER_F16)` and the `.clothnet.bin` carries `f16` weights.

| Backend / target | Support level | Verification leg |
|---|---|---|
| Linux Vulkan (RTX 5080 / 5090, lavapipe CI) | Full `LearnedGpu` (`f32` + optional `f16`) | Lavapipe functional parity in unit/integration tests; RTX 5080 perf & replay digest on the test machine |
| Windows DX12 (RTX 3080) | Full `LearnedGpu` (`f32` + optional `f16`) | Native Windows build + DX12 functional & timing run on a test machine |
| macOS Metal (Apple Silicon M-series) | Full `LearnedGpu` (`f32` + optional `f16`) | Native macOS build + Metal functional & timing run on Mac |
| Steam Deck (AMD RDNA2, RADV Vulkan) | Full `LearnedGpu` on hero LOD + `XpbdLod` crowd fallback | Deck runtime timing & replay digest run |
| OpenGL / GLES 3.1+ compute | Full `LearnedGpu` (`f32`) when compute + 8 SSBOs present; else `XpbdLod` | Desktop GL compute functional & replay digest test |
| Android Mali (Pixel 9 Pro, Vulkan) | `LearnedGpu` (`f32`) tested and measured; mobile preset defaults to `XpbdLod` if GPU cost exceeds `2.5 ms` budget | `cargo ndk -t arm64-v8a` build + Pixel 9 Pro Vulkan test & measurement |
| iOS Metal (iPhone / iPad, ADR-10926) | Full `LearnedGpu` (`f32`/`f16`) compiled and verified on the Mac | Mac build (`aarch64-apple-ios` / `-sim`) + Metal smoke check |
| WebGL2 / no-compute adapters | Automatic `XpbdLod -> Skinned` fallback | Capability-gate unit test |

### 11.10 Training tool and data provenance rules

**Placement:** desktop-only module `regia_asset_pipeline::cloth_train` (Layer 5), driven by CLI `regia cloth train`
(`regia_cli`, Layer 6). Never linked by any runtime crate (Layers 0–4) and adds **no ML framework dependency** (no
PyTorch, candle, burn, ONNX or Python).

**Hand-written forward and backward passes (fixed 113,574-parameter architecture):**

- Forward pass evaluates the exact § 11.4 `LearnedOptimizer` on GPU compute (WGSL) or CPU `f64` reference.
- Unsupervised loss per episode step is the exact incremental potential at the constrained proposal:
  `L(theta) = E_total(proposal)` (inertia + gravity + stretch + bending with non-zero `theta_0` + stitch + soft
  attach + body contact/friction + cloth contact/friction).
- **No teacher and no BPTT:** `dL / d(proposal)` is the exact analytic energy gradient `∇E_total(proposal)` (reusing
  the runtime energy-gradient kernel directly), masked by pins through `constrain`, and backpropagated through a
  single iteration of `direction_head`, `scale_head`, `output_norm`, `MeanGraphBlock` (MLP, `LayerNorm`, neighbor
  mean transpose, `LayerNorm`) and `input_encoder`. History `(prev_grad, prev_update, log_scale)` is detached across
  iterations.
- **CPU `f64` gradient verification:** a unit test checks every parameter's analytic backward gradient against
  four-point central finite differences (`h = 5e-4`, ADR-17671) on a seeded toy garment (`rel_err < 1e-5` across all
  113,574 parameters).
- **Mini-batching and optimizer (assumed from unread `train/config.py`):**
  - Mini-batch of `B` concurrent episodes (`B = 8` default, configurable); sum per-episode losses and divide
    parameter gradients by `B`.
  - **AdamW** (`lr = 1e-4` with linear warmup over 2,000 steps and cosine decay to `1e-6`, `beta1 = 0.9`,
    `beta2 = 0.999`, `eps = 1e-8`, weight decay `1e-4`, global gradient L2 norm clip `1.0`).
  - Default full training run: `500,000` steps (~1 hour on an RTX 5080 / 4090-class card; VRAM cap `<= 10 GiB`).
- **Sample rejection & episode reset:**
  - Reject and re-sample a step if `L`, `proposal`, any gradient, or `log_scale` is non-finite or invalid.
  - Reset an episode when `> 5 %` of edges exceed strain `2.5` or when it reaches its sampled horizon `num_steps`.
- **Episode sampling & curriculum (assumed details pinned):**
  - Horizon unlock curriculum: starts at `16` substeps and unlocks linearly up to `256` substeps over the first
    `100,000` steps.
  - Per-episode randomization: `dt` subdivision (`1/120` to `1/300 s`), `edge_ke` log-uniform in `[1e-5, 1e-1]`,
    `tri_ke` log-uniform in `[1.0, 100.0]`, `tri_ka` log-uniform in `[2.0, 200.0]`, `density` in `[0.08, 0.8]`,
    `friction` in `[0.1, 1.0]`, non-zero rest dihedrals `theta_0` (flat + creased collars/pleats up to `±1.2 rad`),
    cloth self-contact enabled with probability `0.7`, iteration budget `K in [5, 30]`, and random motion clip
    offset.

**Data & licence rules (HARD, ADR-15602 point 3):**

1. Training inputs MUST come **solely from Regia-owned assets**: procedural/starter-content character bodies,
   Regia-owned pattern-sewn garments (single-layer and multi-layer: shirt, jacket, trousers, tunic+vest, cape,
   skirt), and Regia-owned motion clips (walk, run, sprint, turn, crouch, jump, ragdoll fall). Every training run
   reads a `dataset-manifest.ron` naming each asset and its `"Regia-owned"` / `"CC0-1.0"` license tag and refuses to
   start if any asset lacks a verified tag.
2. **Forbidden data:** SMPL bodies, HOOD, ContourCraft, VTO-Dataset, AMASS/CMU motions, and any third-party dataset
   without an owner-cleared commercial license are strictly forbidden.
3. **Forbidden checkpoint:** upstream's `checkpoints/2026-12-05.pt` is **never** downloaded into the repo, never
   converted, never fine-tuned from, and never shipped.
4. **Port-parity fixtures:** all unit and cross-backend parity tests use deterministic **seeded random weights**
   generated in-tree from a fixed seed, never upstream weights.
5. Output `.clothnet.bin` v1 records the dataset manifest BLAKE3 hash, step count, seed, license string
   (`"Regia-owned"`), and weights BLAKE3 content hash ([garment.md](../formats/garment.md)).

### 11.11 Agent surface and book pages

Extends `regia_agent::cloth::install_cloth_methods` in the existing `physics.cloth_*` namespace (additive only;
`physics.cloth_stats` and all existing fields of `physics.cloth_inspect` stay unchanged):

| Method | Class | New / extended params | New / extended result fields |
|---|---|---|---|
| `physics.cloth_inspect` | `read` | adds optional `check_intersections?: bool` (default `false`) | per solver adds: `solver` (`"learned_gpu" \| "xpbd" \| "skinned"`), `requested_solver` (`"auto" \| "learned_gpu" \| "xpbd" \| "skinned"`), `iterations`, `iteration_budget: { min, max, active }`, `fallback_level` (`0 \| 1 \| 2`), `fallback_reason`, `residual`, `intersections` (`u32 \| null`), `gpu_ms` (`f32 \| null`), `replay_digest`, `dat_enabled`, `dat_truncations`, `broad_phase_refreshes`, `nan_faults`; top level adds `learned_budget: { max_gpu_ms, used_gpu_ms, max_learned_characters, active_learned_characters }` |
| `physics.cloth_set_params` | `play` | `patch` adds `solver`, `learned_iterations` (`1..=30`), `dat` (`bool`), `learned_max_distance` (`> 0`) | echoed in `applied` and `params` |
| `physics.cloth_set_budget` | `play` | `max_gpu_ms?` (`>= 0`), `max_learned_characters?` (`0..=256`) | `{ max_gpu_ms, max_learned_characters, active_learned_characters, used_gpu_ms }` |

**Protocol error codes (`data.reason`, lowercase ASCII + digits + `_`):**

`garment_asset_invalid`, `garment_unsupported_version`, `garment_bad_layer`, `garment_bad_stitch`,
`garment_bad_pattern`, `clothnet_invalid`, `clothnet_unsupported_version`, `clothnet_hash_mismatch`,
`cloth_gpu_unavailable`, `cloth_solver_fault`.

**Book pages (Rule 8, delivered by `v096-cloth-character-integration`):**

- Extend `book/agents/cloth.md` with the new `physics.cloth_inspect` fields, `physics.cloth_set_params` keys,
  `physics.cloth_set_budget`, error codes, and learned-cloth verification recipes (0 intersections, same-device
  `replay_digest`, budget demotion, NaN guard).
- Add `book/agents/garments.md` documenting `.garment.ron`, `.garment.bin`, `.clothnet.bin`, `regia cloth train`,
  and agent inspection workflows.
- Add rows to `book/COVERAGE.md` (§ 2 for `physics.cloth_set_budget` and § 4 for `garment`, `cooked-garment`,
  `clothnet`) and `book/SUMMARY.md`.

### 11.12 Editor cloth panel

Extend `regia_editor::cloth_panel` (`crates/regia_editor/src/cloth_panel.rs`) to open `.garment.ron` files
alongside `.cloth.ron` and `.soft.ron`:

- **Solver choice & telemetry:** combo box (`Auto`, `Learned GPU`, `XPBD`, `Skinned`), `iterations` slider
  (`1..=30`), `DAT` toggle, `.clothnet.bin` model picker showing verified BLAKE3 hash and precision (`f32`/`f16`),
  and a live telemetry strip (`fallback_level`, `gpu_ms`, `residual`, `intersections`, `nan_faults`).
- **Garment map paint:** reuses the panel's existing brush and undo stack over `.garment.ron` per-vertex maps
  (`tri_ke`, `tri_ka`, `edge_ke`, `density`, `friction`, `pin`, `attach`, `layer`) per garment layer.
- **Live preview:** simulate-preview toggle steps the garment using the selected solver (GPU compute when
  `LearnedGpu` is selected and compute is available, automatically falling back to XPBD preview otherwise), with an
  optional intersection-highlight gizmo in the `cloth` gizmo group.
- **Agent parity (`specs/23` § 3.9):** extend `editor.cloth_panel_state` and `editor.cloth_panel_edit` for every new
  control (`solver`, `learned_iterations`, `dat`, `model`, active layer, garment maps); `agent_parity_scan` stays
  green with zero unclassified widgets.

### 11.13 Build-acceptance criteria and platform legs

The eight build changes of ADR-15602 implement § 11 in dependency order. No unit test asserts wall-clock duration
(`elapsed() < X`); GPU timing bars are measured by benchmark harnesses / `physics.cloth_inspect` GPU timestamp
queries and recorded in the work report.

| # | Lane | READY line | Depends on | Conflict domain |
|---|---|---|---|---|
| 1 | `v096-cloth-gpu-energy` | `CLOTHENERGY READY <head40>` | spec | `regia_physics/Cargo.toml` (`cloth-gpu` feature), `regia_physics/src/cloth/learned/{mod,ref_energy,gpu_energy}.rs`, `learned/shaders/energy-*.wgsl`, `xtask/src/feature_matrix.rs` |
| 2 | `v096-cloth-gpu-contact` | `CLOTHCONTACT READY <head40>` | spec | `regia_physics/src/cloth/learned/{lbvh,contact,dat}.rs`, `learned/shaders/{lbvh,contact,dat}-*.wgsl` |
| 3 | `v096-cloth-nedo-net` | `CLOTHNET READY <head40>` | spec | `regia_physics/src/cloth/learned/{weights,net,solver,guard}.rs`, `learned/shaders/net-*.wgsl` |
| 4 | `v096-cloth-garment-format` | `CLOTHFORMAT READY <head40>` | spec | `regia_physics/src/cloth/garment.rs`, `regia_asset_pipeline/src/garment_cook.rs`, `xtask/src/check_formats.rs`, `regia_project_upgrade`, `docs/specs/12-assets.md` § 4a, corpus & fuzz targets |
| 5 | `v096-cloth-train-tool` | `CLOTHTRAIN READY <head40>` | 1, 2, 3 | `regia_asset_pipeline/src/cloth_train/`, `regia_cli/src/cloth_train.rs`, Regia-owned training dataset generator & first trained `.clothnet.bin` |
| 6 | `v096-cloth-character-integration` | `CLOTHCHAR READY <head40>` | 3, 4 | `regia_framework/src/cloth.rs` (garment glue, ragdoll drive, fallback, budget), `regia_agent/src/cloth.rs`, `regia_editor/src/cloth_panel.rs`, `book/agents/{cloth,garments}.md`, `book/{COVERAGE,SUMMARY}.md`, crew-clothing sample |
| 7 | `v096-cloth-platform-proof` | `CLOTHPLAT READY <head40>` | 5, 6 | Platform bench & proof harness, `docs/perf-log.md` entries, multi-backend verification reports |
| 8 | `v096-cloth-integ` | `CLOTHINTEG READY <head40>` | 1–7 | Integration branch merge, full preflight, feature matrix, `check-formats`, `notices --check`, `check-provenance`, `manual`, release notes |

#### Lane 1: `v096-cloth-gpu-energy` (`CLOTHENERGY READY <head40>`)
- **Acceptance:**
  1. `regia_physics` builds cleanly with `--no-default-features` (zero `wgpu` dependency; `check-server-build` green)
     and with `--features cloth-gpu`; feature row added to `xtask/src/feature_matrix.rs`.
  2. CPU `f64` reference (`ref_energy`) passes central finite-difference gradient checks (`h = 1e-6`, relative error
     `< 1e-5`) for every term: inertia, gravity, wind, stretch (both `det >= 1e-20` and `det < 1e-20` linear
     extension), dihedral bending (with flat `theta_0 = 0` and non-zero `theta_0 in {-1.0, +0.75}` rad, plus
     degenerate skip `< 1e-6`), stitches (`rest_length == 0` and `> 0`), soft attachment, and Stable Neo-Hookean tets.
  3. WGSL energy-gradient shaders pass `naga` validation (`check-shaders`), use `<= 8` storage buffers and
     `<= 16 KiB` workgroup memory, and contain zero float atomics and zero `atomic<i64>`.
  4. WGSL gradients match CPU `f64` reference within `1e-4` relative / `1e-5` absolute on lavapipe and real GPU for
     a 2-layer cloth mesh with non-zero rest dihedrals and stitches.
  5. `Q31.32` dual-`atomic<u32>` reduction test proves bit-exact output under reversed triangle/hinge input order and
     sets `FLAG_NON_FINITE` cleanly on injected NaN/Inf without corrupting accumulators.
  6. Ported files carry Apache-2.0 attribution headers and `docs/ported-sources.toml` entries.
- **Platform legs owed:** Linux (lavapipe + `check-server-build`), Windows-GNU/MSVC check, Android `cargo ndk -t arm64-v8a check`, macOS/iOS check owed to Mac.

#### Lane 2: `v096-cloth-gpu-contact` (`CLOTHCONTACT READY <head40>`)
- **Acceptance:**
  1. GPU Karras LBVH + deterministic two-pass VT/EE pair extraction achieves **100 % recall** (0 missed pairs within
     `query_radius = 0.02 m`) against a brute-force CPU all-pairs oracle on a folded 2-layer cloth + coarse body mesh.
  2. 2-ring CSR exclusion filter rejects 100 % of pairs within 2 edge hops and 0 % of pairs at 3+ hops.
  3. Contact potential + smooth Coulomb friction gradients match the CPU `f64` finite-difference oracle (`< 1e-5`
     CPU, `< 1e-4` rel / `1e-5` abs WGSL vs CPU) for analytical sphere/capsule proxies, body mesh VT/EE, and cloth
     VT/EE, including zero-slip `u_t = 0` (no `0/0` NaN).
  4. DAT truncation (positive-`f32` `bitcast<u32>` `atomicMin` + quadratic ball clamp around `x_ref`) produces **0
     triangle-triangle intersections** on a two-layer colliding drop and a folded-sheet compression test over 3,000
     substeps (`10 s` at `dt = 1/300`).
  5. Broad-phase refresh triggers whenever `alpha < 1.0` or displacement reaches `refresh_radius`; pair buffer
     overflow sets `dropped_contact_pairs` deterministically without GPU fault.
  6. Ported DAT code carries Apache-2.0 attribution headers and `docs/ported-sources.toml` entries.
- **Platform legs owed:** Linux (lavapipe + RTX 5080 card test), Windows check, Android `cargo ndk -t arm64-v8a check`, macOS/iOS check owed to Mac.

#### Lane 3: `v096-cloth-nedo-net` (`CLOTHNET READY <head40>`)
- **Acceptance:**
  1. Exact 113,574-parameter `LearnedOptimizer` implemented in CPU `f64` reference and WGSL (`f32` default + optional
     `f16` variant gated on `SHADER_F16`), using `Q31.32` dual-`atomic<u32>` for RMS, neighbor mean pool and global
     `scale_head` mean pool; zero float atomics.
  2. Parity tests using **seeded random weights** (never upstream weights) match WGSL forward vs CPU `f64` forward
     within `1e-4` (`f32`) and `5e-3` (`f16`) on multi-layer garments with pinned and free vertices.
  3. Full solver loop (gradient -> network -> constrain -> DAT -> accept, with `log_scale` clamped to
     `[-20.0, ln(0.5 * gamma * query_radius)]`) runs end-to-end on GPU and passes **same-device replay digest**:
     two fresh 300-step runs on the same device produce identical 64-bit `replay_digest()`.
  4. NaN and explosion guard test: injecting NaN into vertex positions or a `1e6` impulse triggers `FLAG_NON_FINITE`
     / `FLAG_EXPLOSION` on the same substep, snaps the garment to its skinned pose with zero non-finite output
     vertices, increments fault counters, and leaves sibling garments untouched.
  5. Ported NeDO files carry Apache-2.0 attribution headers and `docs/ported-sources.toml` entries.
- **Platform legs owed:** Linux (lavapipe + RTX 5080 card test), Windows check, Android `cargo ndk -t arm64-v8a check`, macOS/iOS check owed to Mac.

#### Lane 4: `v096-cloth-garment-format` (`CLOTHFORMAT READY <head40>`, deadline Sun 2027-01-10 for batch 4)
- **Acceptance:**
  1. Implements `.garment.ron` v1 (`garment`), `.garment.bin` v1 (`cooked-garment`) and `.clothnet.bin` v1
     (`clothnet`) exactly as specified in [garment.md](../formats/garment.md).
  2. `.cloth.ron` v1, `.cloth.bin` v1, `.soft.ron` v2 and `.soft.bin` v1 schemas and committed hashes in
     `docs/formats/format-hashes.ron` remain **100 % unchanged** (strictly additive to batch 4).
  3. Canonical RON writer round-trips byte-identically; unknown fields refused; `format_version` checked before
     typed parse; v2+ fixtures fail with `garment_unsupported_version` / `clothnet_unsupported_version`; truncated
     or trailing-byte binary files fail with `garment_asset_invalid` / `clothnet_invalid`; BLAKE3 model hash
     mismatch fails with `clothnet_hash_mismatch`.
  4. Desktop cooker (`regia_asset_pipeline::garment_cook`) computes 2D pattern `D_m`, rest dihedrals, 2-ring CSR
     tables, stitched graph adjacency, XPBD fallback LOD constraints and render bindings; cooking the same source
     twice is byte-identical.
  5. Registered in `xtask/src/check_formats.rs`, `docs/specs/12-assets.md` § 4a (batch 4 rows), `regia_project_upgrade`,
     old-bytes corpus (`garment/v1.garment.ron`, `cooked-garment/v1.garment.bin`, `clothnet/v1.clothnet.bin`) and
     fuzz targets (`garment-ron`, `garment-bin`, `clothnet-bin`). `cargo xtask check-formats` and `upgrade_project`
     tests pass.
- **Platform legs owed:** Linux, Windows check, Android `cargo ndk -t arm64-v8a check`, macOS check owed to Mac.

#### Lane 5: `v096-cloth-train-tool` (`CLOTHTRAIN READY <head40>`)
- **Acceptance:**
  1. Desktop-only `regia_asset_pipeline::cloth_train` + CLI `regia cloth train` links into zero runtime crates
     (`cargo xtask check-layers` green) and adds zero ML framework dependencies.
  2. Hand-written backward pass matches CPU `f64` four-point central finite differences (`h = 5e-4`, ADR-17671,
     relative error `< 1e-5`) across all 113,574 parameters for a full single-iteration step including
     non-zero rest dihedrals and contact.
  3. Dataset provenance validator refuses any manifest missing `"Regia-owned"` / `"CC0-1.0"` tags or referencing
     forbidden datasets (SMPL, HOOD, ContourCraft, VTO-Dataset, AMASS, CMU) or upstream checkpoints.
  4. Trains the first shipped Regia model (`regia_cloth_v1.clothnet.bin`, `f32`, plus optional `f16` export) solely
     on Regia-owned bodies, garments (including a two-layer crew tunic + jacket) and motions, on a card after the
     v0.9.2 tag.
  5. Trained model verification on held-out Regia test garments (10 s = 600 frames at 60 Hz, DAT on):
     - reduces mean incremental potential by `>= 90 %` relative to zero-update inertial baseline;
     - achieves **0 triangle-triangle intersections** on the two-layer Regia crew-clothing test garment over 10 s;
     - 0 NaN/explosion guard trips at `10` iterations;
     - ships reproducible training manifest + `.clothnet.bin` BLAKE3 hash.
- **Platform legs owed:** Linux (CPU tests + RTX 5080 / RTX 3080 training run booked after v0.9.2 tag), Windows check, macOS check owed to Mac (desktop-only tool; Android verifies runtime does not pull it).

#### Lane 6: `v096-cloth-character-integration` (`CLOTHCHAR READY <head40>`)
- **Acceptance:**
  1. `GarmentSim` / `GarmentSimSource` in `regia_framework::cloth` drives learned GPU cloth from `SkinPalette`
     (animated skeleton) and `Ragdoll` (`Kinematic`, `Powered`, `Limp`, and `recover_snap` get-up) with body proxies
     and optional body collision mesh.
  2. Cosmetic-determinism contract test: `PhysicsWorld::state_digest` is bit-identical with `LearnedGpu` cloth on vs
     off; `regia_net` replication snapshots contain zero learned-cloth state; two same-device runs of a 300-frame
     animated character produce equal `replay_digest()`.
  3. 3-tier fallback chain (`LearnedGpu -> XpbdLod -> Skinned`) tested end-to-end under: distance crossing (10 %
     hysteresis), `max_learned_characters` cap, `max_gpu_ms` budget shedding (iteration reduction then demotion),
     capability-gate off, and injected NaN guard fault (garment snaps to pose, demotes one tier, emits
     `ClothFallbackChanged`, sibling garments unaffected).
  4. Teleport reset (`Teleport` marker and root jump `> teleport_distance`) snaps to skinned pose, clears velocity
     and broad phase, and enters `Settling` within 1 step.
  5. Agent methods (`physics.cloth_inspect` extended fields + `check_intersections`, `physics.cloth_set_params`
     extended keys, `physics.cloth_set_budget`) pass integration tests; `book/agents/cloth.md`,
     `book/agents/garments.md`, `book/COVERAGE.md` and `book/SUMMARY.md` updated; `cargo xtask agent-coverage` and
     `book-check` pass.
  6. Editor cloth panel (`regia_editor::cloth_panel`) opens `.garment.ron`, switches solver, selects `.clothnet.bin`,
     paints garment maps with undo, runs live preview, and passes `agent_parity_scan`.
  7. Crew-clothing sample (100 % Regia-owned assets: rigged character + two-layer garment + animated locomotion +
     ragdoll fall) runs headlessly with **0 intersections** over 10 s and renders cleanly (golden screenshot marked
     for lead bless).
- **Platform legs owed:** Linux (lavapipe + RTX 5080), Windows check, Android `cargo ndk -t arm64-v8a check`, macOS check owed to Mac.

#### Lane 7: `v096-cloth-platform-proof` (`CLOTHPLAT READY <head40>`)
- **Acceptance (measured on real hardware, recorded in `docs/perf-log.md` and work report):**
  1. **Linux Vulkan (RTX 5080, the test machine):** hero two-layer garment (10K–15K sim tris, 2 substeps × 10 iterations or 5
     substeps × 5 iterations, DAT on): `<= 2.0 ms` GPU time per character per 60 Hz frame, **0 intersections** over
     10 s, same-device `replay_digest()` equal across 2 runs; 45K-tri stress garment: `<= 6.0 ms` at 5 iterations
     and `<= 16.0 ms` at 20 iterations with **0 intersections**; 8-character crowd respects `max_gpu_ms = 2.0 ms` via
     adaptive shedding.
  2. **Steam Deck (RDNA2, RADV Vulkan):** Deck hero LOD (5K–8K sim tris, 2 substeps × 5 iterations, DAT on):
     `<= 3.5 ms` GPU time per hero character per 60 Hz frame, **0 intersections** over 10 s, same-device
     `replay_digest()` equal; 4-character crowd caps at `max_learned_characters = 2` with remainder on `XpbdLod`.
  3. **Windows DX12 (RTX a test machine):** hero two-layer garment `<= 2.5 ms`/frame, **0 intersections** over 10 s,
     same-device `replay_digest()` equal.
  4. **macOS Metal (Apple Silicon Mac):** hero two-layer garment `<= 3.0 ms`/frame, **0 intersections** over 10 s,
     same-device `replay_digest()` equal.
  5. **OpenGL / GLES compute (desktop Linux GL compute):** functional parity, **0 intersections** over 10 s,
     same-device `replay_digest()` equal, GPU ms recorded.
  6. **Android Mali (Pixel 9 Pro, Vulkan):** mobile LOD (3K–5K sim tris, 2 substeps × 5 iterations, DAT on) runs
     without validation/driver errors, **0 intersections** over 10 s, same-device `replay_digest()` equal; GPU ms
     recorded, and if measured `gpu_ms > 2.5 ms` the Android default preset is confirmed to route to `XpbdLod`
     automatically.
  7. **iOS Metal (checked on the Mac — Simulator and/or iOS test device):** compiles for `aarch64-apple-ios` and
     `aarch64-apple-ios-sim`, passes Metal compute smoke test (**0 intersections**, same-device `replay_digest()`
     equal).
- **Platform legs owed:** ALL — Linux Vulkan (5080), Steam Deck, Windows DX12 (a test machine), macOS Metal, Desktop GL compute, Android Mali (Pixel 9 Pro), iOS Metal on Mac.

#### Lane 8: `v096-cloth-integ` (`CLOTHINTEG READY <head40>`)
- **Acceptance:**
  1. Merges lanes 1–7 cleanly onto the v0.9.6 integration branch with zero regressions in existing CPU XPBD cloth
     and soft-body tests.
  2. Full `cargo xtask preflight` green (fmt, clippy `-D warnings --all-targets`, rustdoc `-D warnings`,
     `check-formats`, `check-features`, `check-layers`, `check-server-build`, `check-shaders`, `check-provenance`,
     `notices --check`, `book-check`, `agent-coverage`, `editor-agent-coverage`, `det-scan`, `comment-lint`,
     `check-partner-names`, `perf-budgets --counts-only --enforce`, doctests).
  3. All cross-cutting coverage tests pass (`book_cli_coverage`, `upgrade_project`, `shader_sources`, `fuzz_targets`,
     `agent_parity_scan`).
  4. Format batch 4 hashes locked (`docs/formats/format-hashes.ron`) with `.cloth.ron` v1 untouched, on or before
     Sun 2027-01-10.
  5. Consolidated v0.9.6 release notes fragment written.
- **Platform legs owed:** Full release gate matrix (Linux, Windows, Android aarch64, Steam Deck, macOS; iOS on Mac).

### 11.14 Unverified upstream assumptions

During specification the upstream source notes (`NEDO-NOTES.md`) covered `network.py`, `fused.py`, `solver.py`,
`graph.py`, `dat.py`, `kernels.py`, `physical.py`, `stitch.py` (summary), `config.py`, `batch.py`, `pool.py`, and
`runner.py`, while `energy/contact.py`, `collision/separators.py`, `body.py`, `hash.py`, `topology.py`,
`train/dataset.py`, `train/config.py`, `state.py`, and the paper PDF were unread. The table below pins every
assumption made for those gaps so all build changes implement one consistent contract:

| Area | Unread upstream file | Regia specification decision (pinned contract) |
|---|---|---|
| Initial `log_scale` per substep | `state.py` | Reset to `model.log_scale_init` stored in `.clothnet.bin` (default `[ln(1e-3); 3]`) at substep start; `prev_grad = 0`, `prev_update = 0`. |
| Gradient RMS denominator | `network.py` / `state.py` | `sqrt(sum_{free} ||g||^2 / (3 * max(|V_free|, 1)) + rms_eps)` with `rms_eps = 1e-8` (stored in `.clothnet.bin`). |
| GELU formula | `network.py` | Standard tanh-`GELU` approximation (portable in core WGSL without `erf`), shared by forward, CPU `f64` reference and training backward. |
| Contact potential & friction | `energy/contact.py` | One-sided `C^1` quadratic penalty `0.5 * k_contact * (d_hat - d)^2` (tolerates initial proxy overlap) + Li et al. 2020 IPC `C^1` friction mollifier with `friction_eps = 0.01 m/s` and lagged normal force. |
| Stitch energy | `energy/stitch.py` | Harmonic spring `0.5 * k_stitch * (||x_u - x_v|| - rest_length)^2` (default `k_stitch = 1000.0`). |
| DAT division planes & refresh radius | `collision/separators.py`, `dat.py` | Closest-point Voronoi VT/EE midpoint plane (`0.5*(p+q)`, normal `normalize(p-q)` with `x_ref`-oriented fallback); `refresh_radius = 0.8 * truncation_radius` (`0.0068 m`). |
| Broad phase & 2-ring topology | `hash.py`, `topology.py`, `body.py` | GPU Karras 2012 LBVH + deterministic two-pass count-then-write pair extraction; CSR 2-ring exclusion table cooked into `.garment.bin`; analytical `ClothBodyProxy` + optional skinned body mesh LBVH. |
| Training optimizer & curriculum | `train/config.py`, `train/dataset.py` | AdamW (`lr = 1e-4` cosine decay to `1e-6`, `beta1 = 0.9`, `beta2 = 0.999`, `wd = 1e-4`, grad clip `1.0`), batch `8`, horizon `16 -> 256` over `100K` steps, `500K` total steps, 100 % Regia-owned datasets. |

### 11.3 Garment units and importer mapping

The values of a `.garment.ron` layer are physical, so that the XPBD solver and a learned solver read the same cloth
from one file (ADR-16745). [`docs/formats/garment.md`](../formats/garment.md) is the full reference.

| Value | Unit | Definition |
|---|---|---|
| `tri_ke`, `tri_ka` | N/m | Membrane energy per rest area, `W = tri_ke/2 (\|F\|² - 2) - tri_ke (J - 1) + (tri_ka + tri_ke)/2 (J - 1)²`. XPBD holds its small-strain form. |
| `edge_ke` | N | `E = 1/2 edge_ke L_rest (theta - theta_rest)²` per hinge |
| `attach_stiffness` | N/m | Per unit of the `attach` map (`0..=1`) |
| `attach_slack` | m | No force within this distance of the target |
| `attach_damping` | s | Force per relative velocity divided by the spring stiffness (stiffness-proportional Rayleigh damping) |
| `density` | kg/m² | |

Importer mapping:

- Young's modulus `E`, thickness `h`, Poisson ratio `nu`: `tri_ke = E h / (2 (1 + nu))`, `tri_ka = E h nu / (1 - nu²)`.
- Bending rigidity `D`: `D / w_h` per hinge, `w_h` the width of cloth the hinge bends (the area of its two triangles over
  its length); a vertex takes the mean over its hinges, not `D` over the mean width. Equilateral triangles keep `D` in
  every direction. Square cells with a diagonal are about a quarter softer along their rows at any resolution.
- Springs `k_i` to the body: `attach_stiffness = max(500, largest k_i)`, `attach[i] = k_i / attach_stiffness`. Dampers
  `c_i`: the median of `c_i / (attach_stiffness attach[i])`, weighted by `attach[i]`.
- `joint_pins` only for attachments the source marks as fixed or locked, or gives an infinite stiffness.

A pinned vertex in `joint_pins` has the target `joint_world * joint_bind_inverse * rest_position`. With
`skeleton: None` a garment uses the skeleton of the entity it is bound to; without one it follows the entity's
transform, and `joint_pins` or `stand_ins` answer `garment_bind_no_skeleton`.

Tests (`crates/regia_physics/tests/cloth_garment.rs`): a patch stretched by 1 % carries the plane-stress force within
2 %, a cantilever strip bends as an Euler-Bernoulli beam within 10 %, a damped attachment decays at the rate of its
seconds, and `ClothPreview` matches a solver stepped by `ClothPlugin` bit for bit.

### 11.15 Fabric units, sewing and freezing

`regia_physics::cloth::fabric` describes a garment layer in the units textile laboratories measure (ADR-17659). The
solver's compliances follow from these values and the rest triangles alone.

| Value | Unit | Symbol | From a Kawabata sheet |
|---|---|---|---|
| `weight` | g/m² | `w` | mg/cm² × 10 |
| `bending` | µN·m | `D` | `B` in gf·cm²/cm × 98.07 |
| `stretch_warp`, `stretch_weft` | N/m | `E_p`, `E_t` | 490 N/m over the strain `EMT` at that load |
| `shear` | N/m | `G` | `G` in gf/(cm·deg) × 56.2 |
| `poisson` | 1 | `ν` | Geometric mean of both directions |
| `hysteresis` | mN | `H` | `2HB` in gf·cm/cm × 9.807 |

An interlining adds its weight to `w` and its bending rigidity to `D`. Warp is the second pattern axis, weft the first.

**Mass.** A triangle of rest area `A` weighs `A w / 1000` kg; each corner takes a third. The sum over a panel is its area
times its weight on every mesh.

**Stretch and shear.** Strain in the pattern plane is `ε = (ε_t, ε_p, γ)`. Hooke's law for an orthotropic sheet is
`ε = S σ`, with `σ` in N/m and

`S = [[1/E_t, −ν/√(E_t E_p), 0], [−ν/√(E_t E_p), 1/E_p, 0], [0, 0, 1/G]]`.

`S` is positive definite for `ν < 1`. A linear triangle has one strain, with energy `A/2 εᵀ S⁻¹ ε`. Its three edges
stretch by `C_i = L_i d_iᵀ ε d_i`, a linear and invertible map of `ε`, so the same energy is `½ Cᵀ α⁻¹ C` with

`α_ij = L_i L_j / A · (d_i⊗d_i) : S : (d_j⊗d_j)`.

`α` is the XPBD compliance block of the triangle, in m/N.

**Bending.** A sheet with rigidity `D` stores `D/2 κ:κ` per area. Per triangle the curvature is taken constant,
`κ = Σ_i φ_i L_i / A · n_i⊗n_i`, with half the fold angle `φ_i = θ_i / 2` and the in-plane normal `n_i` of edge `i`. The
half belongs to this triangle, the other half to the one across. The energy `A D/2 κ:κ` is `½ φᵀ K φ` with

`K_ij = D L_i L_j / A · (n_i·n_j)²`,

and XPBD takes `K⁻¹`, in 1/(N·m). Free edges carry no moment, so their rows and columns of `K⁻¹` are zero. Unlike a
stiffness per hinge, this does not depend on how the edges run through a fold: a cylinder of any axis has the energy of
the sheet.

**Bending friction.** `H` is the distance between the bending and the unbending branch of the moment curve, so the
threads resist with `M_f = H / 2` per width. A spring of rigidity `D_f = M_f / κ_s`, in parallel with `D`, hangs on an
anchor that slips once the curvature since the anchor passes `κ_s = 10` 1/m. Both springs are one constraint of rigidity
`D + D_f` around `φ⁰ + (φ_a − φ⁰) D_f / (D + D_f)`.

**Why the feel does not depend on the settings.** `α` and `K⁻¹` are integrals of the material over the rest triangle and
hold no step size. XPBD divides them by `h²` in each substep, which cancels the `h²` of its inertia term. A finer mesh
divides the same energy over more triangles. Two effects remain. Drag takes the share `damping × h` off the weight at
rest. Iterations that do not converge leave the cloth softer, in stretch and in bending. With cells of size `a`, SI units
and `w` in kg/m², bending needs more substeps or iterations once `D h² / (w a⁴)` passes about 0.3: a cloth of 400 g/m² and
490 µN·m with 3 mm cells droops 12 % too far with 64 substeps of 4 iterations each. A light sheet that carries a
much heavier one stretches too far for the same reason.

**Check.** A strip of length `L` clamped level droops by the angle `θ` of its chord with
`tan θ / cos(θ/2) = L³ / (8 c³)` and the bending length `c = (D / (w g))^(1/3)`, all in SI units (Peirce 1930).

**Garment file.** Garment v1 holds `density = w`, `tri_ke` and `tri_ka` of the isotropic sheet with stretch stiffness
`√(E_p E_t)` and the same `ν`, and `edge_ke = D / (0.866 L)` for a mean edge length `L`. It has no field for `E_p` apart
from `E_t`, for `G`, `H` or an interlining. These live in the Rust table `FABRICS` and in what a program or the agent
protocol sets on a running garment.

**Sewing.** `ClothPreview::sew` closes the stitches that are not welded from where the pieces lie. Gravity is off, and in
each fixed step a stitch's rest length is its present length less 0.2 m/s times the step. When no stitch is more than
0.5 mm longer than its own rest length, the stitches get their own length and stiffness back and gravity comes on. Every
iteration sweeps the stitches once more after the sheets, so what has not converged shows as stretch in the cloth and not
as an open seam. The garment is settled after 30 steps in a row with every particle below 0.02 m/s. A blocked seam stays
in `closing`.

**Freezing.** `ClothPreview::freeze` gives the particles of a layer infinite mass and no velocity. Collisions and stitches
still see them. `thaw` gives each one its mass back.

Only the XPBD solver takes fabrics, sewing and freezing. Layers without a fabric keep the constraints of § 11.3 and
their digest.

Tests (`crates/regia_physics/tests/cloth_fabric.rs`): the droop at three mesh densities is within 5 % of the formula,
panels weigh their area times their weight, a loaded strip strains by load over stiffness along each axis within 5 %,
seams are closed below 1 mm before gravity and after settling, and a frozen piece keeps its bits while another is sewn.

## 12. Provenance

Algorithm sources (public sources only; the shared rows are in `docs/provenance.md`, "Cloth and soft body spec" and "Learned GPU cloth"):

| Area | Algorithm/behavior | Public source |
|---|---|---|
| Solver core, compliance, volume constraints | XPBD with compliance; distance, tetra-volume constraints | Macklin, Müller, Chentanez, "XPBD: Position-Based Simulation of Compliant Constrained Dynamics", MIG 2016 |
| Constraint projection, pressure | Position based dynamics; distance, bend, closed-mesh volume constraints | Müller, Heidelberger, Hennix, Ratcliff, "Position Based Dynamics", JVCIR 18(2), 2007 |
| Shape matching | Best-fit rotation by polar decomposition, clusters, linear blend, plasticity | Müller, Heidelberger, Teschner, Gross, "Meshless Deformations Based on Shape Matching", SIGGRAPH 2005 |
| Substepping | Many substeps with one iteration | Macklin, Storey, Lu, Terdiman, Chentanez, Jeschke, Müller, "Small Steps in Physics Simulation", SCA 2019 |
| Tethers | Long-range attachments to fixed vertices limit stretch | Kim, Chentanez, Müller, "Long Range Attachments: A Method to Simulate Inextensible Clothing in Computer Games", SCA 2012 |
| Self-collision broad phase (CPU) | Uniform grid of particles, counting sort | Teschner, Heidelberger, Müller, Pomeranets, Gross, "Optimized Spatial Hashing for Collision Detection of Deformable Objects", VMV 2003 |
| Vertex-triangle self-collision (CPU) | Point-triangle proximity with thickness, barycentric repulsion, friction, inelastic contact | Bridson, Fedkiw, Anderson, "Robust Treatment of Collisions, Contact and Friction for Cloth Animation", SIGGRAPH 2002 |
| Wind | Flat-plate drag and lift, quadratic in relative speed | Anderson, *Fundamentals of Aerodynamics* (flat-plate model) |
| Map relax | Laplacian smoothing over mesh edges | Taubin, "A Signal Processing Approach to Fair Surface Design", SIGGRAPH 1995 |
| Garment membrane | Block XPBD constraint on the three edge lengths of a triangle, plane-stress compliance | Macklin, Müller, Chentanez, XPBD, MIG 2016; Delingette, "Triangular Springs for Modeling Nonlinear Membranes", IEEE TVCG 14(2), 2008 |
| Garment membrane energy | Neo-Hookean energy that is finite at any deformation | Smith, de Goes, Kim, "Stable Neo-Hookean Flesh Simulation", ACM TOG 37(2), 2018 |
| Garment hinge stiffness | Dihedral energy with the rest edge length | Grinspun, Hirani, Desbrun, Schröder, "Discrete Shells", SCA 2003 |
| Woven membrane | Orthotropic plane-stress compliance per triangle | Macklin, Müller, Chentanez, XPBD, MIG 2016; Delingette 2008; the law is textbook Hooke's law for an orthotropic sheet |
| Fabric bending | Constant curvature per triangle from its three folds | Grinspun, Gingold, Reisman, Zorin, "Computing discrete shape operators on general meshes", Computer Graphics Forum 25(3), 2006; Tamstorf, Grinspun, "Discrete bending forces and their Jacobians", Graphical Models 75(6), 2013 |
| Droop of a strip | Bending length and chord angle | F. T. Peirce, "The 'Handle' of Cloth as a Measurable Quantity", Journal of the Textile Institute 21, 1930 |
| Tet generation | Cube split into 5 tetrahedra with alternating parity | Standard marching-tetrahedra cube decomposition (e.g. Treece, Prager, Gee, "Regularised marching tetrahedra", Computers & Graphics 1999) |
| Learned GPU cloth solver (§ 11) | Unsupervised learned iterative optimizer (`LearnedOptimizer`), incremental-potential membrane & dihedral energies, fixed-point order-independent reductions | NeDO (`https://github.com/zhojyu/nedo`, Apache-2.0; project page `https://zhoujingyu.com/nedo/`); planned port with attribution, upstream checkpoint never shipped or used |
| Divide-and-Truncate collision (§ 11.5) | Division-plane per-vertex step truncation and reference-ball clamp for intersection-free steps | Newton DAT (`collision/dat.py` in NeDO / Newton, Apache-2.0); planned port with attribution |
| GPU broad phase (§ 11.5) | 30-bit Morton LBVH construction and bottom-up AABB refit | T. Karras, "Maximizing Parallelism in the Construction of BVHs, Octrees, and k-d Trees", HPG 2012 |
| Smooth Coulomb friction (§ 11.3) | `C^1` mollified tangential friction potential with lagged normal force | M. Li, Z. Ferguson, T. Schneider et al., "Incremental Potential Contact: Intersection- and Inversion-free, Large-Deformation Dynamics", SIGGRAPH 2020 |
| Volumetric garment trims (§ 11.3) | Stable Neo-Hookean tetrahedral elasticity | B. Smith, F. De Goes, T. Kim, "Stable Neo-Hookean Flesh Simulation", ACM TOG 37(2), 2018 |
| Closest-point VT/EE separators (§ 11.5) | Voronoi-region closest point on triangle and segment-segment distance | C. Ericson, *Real-Time Collision Detection*, Morgan Kaufmann 2005, §§ 5.1.5, 5.1.9 |
| Training optimizer (§ 11.10) | Decoupled weight-decay Adam (AdamW) | I. Loshchilov, F. Hutter, "Decoupled Weight Decay Regularization", ICLR 2019 |
| Stress-guided re-meshed cloth tearing (§ 2.5, ADR-17299) | Separation tensor fracture plane, stress-guided triangle splitting, sliver snapping, conforming opposite-edge bisection | J. F. O'Brien and J. K. Hodgins, "Graphical Modeling and Animation of Brittle Fracture", ACM SIGGRAPH 1999; T. Pfaff, R. Narain, J. M. de Joya, and J. F. O'Brien, "Adaptive Tearing and Cracking of Thin Sheets", ACM TOG (SIGGRAPH) 33(4), 2014 |

### Project decisions

- **2026-12-13 (ADR-15602):** Place learned GPU cloth for character clothing (NeDO port) in v0.9.6; learned cloth is cosmetic presentation state outside `PhysicsWorld::state_digest`; upstream checkpoint never used for shipped weights; garment format family joins format batch 4 additively by Sun 2027-01-10.

### Public-page citations

Sources-section URLs recorded by the spec writer on 2026-11-08 (ADR-1526; ADR-1661).
These are documentation/reference citations, including public API-reference pages; only the
URLs were transcribed from the external set.

- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>
- <<public engine documentation>>

## 13. Out of scope and follow-ups

Baked cloth (point caches and vertex-animation-texture playback); GPU solving for general non-garment XPBD cloth or
soft bodies; garment resizing across body shapes; fluids and rigid fracture; tearing on the learned GPU
solver (re-meshed tearing ships on CPU XPBD per § 2.5 and ADR-17299); full two-way
coupling (including two-way coupling from learned GPU cloth); continuous collision against thin triangles for CPU
XPBD; a node-graph cloth authoring tool; in-engine garment pattern tailoring (handled externally); garment import
beyond glTF; automatic skin-weight transfer from a body to a sim mesh; SIMD and multithreaded single-solver CPU
stepping; angle-weighted wind splitting; better tet meshing. Parked (O-SPECOUT, ADR-10625; GPU cloth for character
clothing unparked by ADR-15602; re-meshed cloth tearing on CPU XPBD unparked by ADR-17299).

**Un-parked: hair grooms and strands (ADR-15803).** Hair grooms left the parked list for the pre-alpha release:
- Format and guide-curve import: `.groom.ron` v1 (`regia_asset::groom`, [`docs/formats/groom.md`](../formats/groom.md))
  and the shared glTF guide-curve reader (`regia_asset_pipeline::guide_curves`, `hair.groom_import` and
  `hair.groom_get`, [`book/agents/hair-groom.md`](../../book/agents/hair-groom.md)).
- Strand rendering: `regia_render::hair::strands` ([spec 13](13-renderer.md), "Desktop groom strands", ADR-15941).
- Guide dynamics: `regia_animation::hair_sim::HairGuideSim` (ADR-16734), a Verlet step per guide point with a pull
  toward the rest shape, one root-to-tip length projection, and sphere and capsule colliders, all shared with the spring
  bones. It is not a cloth solver and takes no part in `ClothBudget`. `step(dt)`, `seek`, `checkpoint` and
  `world_positions` work without a `World`, for previews and bakes. In a game `regia_framework::hair::HairSimPlugin`
  steps the entities that carry `HairSim`, with wind from `WindField` or else `SceneWind` as for cloth (ADR-2884), and
  hands the pose to the renderer. Out of scope: torsion, hair-to-hair contact, collision along a segment between two
  points, and roots that follow a deforming scalp. Bit-exact for the same build and platform, as § 7 says for cloth; not
  lockstep code. Agent methods `hair.sim_get` and `hair.sim_set`
  ([`book/agents/hair-dynamics.md`](../../book/agents/hair-dynamics.md)).
