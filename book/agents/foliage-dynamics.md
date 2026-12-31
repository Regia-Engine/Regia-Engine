# Foliage dynamics (agents)

Plants with a skeleton move as one coupled system: a parent's motion drives its children and a child's load reaches
its parent (spec 141, ADR-10904). Each plant species is cooked once into a **modal model** of its whole branch
hierarchy (ADR-10974); later changes run it on the GPU, add the wind field and let characters brush through it. This
page covers the cooked model and the method that reads it. The global wind and the stateless sway are on
[Foliage wind and dynamic shadow casters](foliage-wind.md). The message sent for each broken trunk or limb,
`FoliageFractureEvent`, is in [Contracts for sounds and models](film-contracts.md).

## What the cook makes

`regia_asset_pipeline::plant_dynamics::cook_plant_dynamics` reads a `.plantdyn.ron` source and the plant's mesh and
writes a `.plantdyn.bin` ([format](../../docs/formats/plantdyn.md)):

- **Skeleton** from, in order of preference: the spec 68 plant export (its branch axes become bones; the `_WIND` /
  `_WIND_PIVOT` attributes of layout 1 bind each vertex to its own branch exactly), a glTF skin, or an explicit
  skeleton written in the source, or the auto-rig of any static mesh (`binding: AutoRig`, spec 141 § 9.1; see
  [Foliage auto-rig and adopt](foliage-auto-rig.md)).
- **Bones**: no bone longer than a quarter of its branch (a bending branch needs four segments for its second mode);
  above the bone budget (default 64) the shortest nearly straight neighboring segments merge; more than 256 bones is
  `foliage_rig_too_large`.
- **Binding**: one bone and a weight to its parent per vertex, so a vertex on a joint bends smoothly; leaves are
  bound rigidly to the nearest bone of their branch.
- **Physics per bone** from the geometry and the preset: wood mass `ρ π r² L` plus the leaf mass at the bone's
  midpoint, a joint spring from the series compliance of the two half-segments that meet at the joint, drag area and
  center of pressure from the bone and its leaves.
- **Modes**: the lowest 16 (or `modes` in the source) of the coupled hierarchy, mass-normalized, each with its
  damping, angle shape, tip displacement shape, wind projections for the four sample points (root, mid trunk, lower
  crown, upper crown), participation factors for ground motion, and the static residual of the modes left out, so a
  few modes still give the right static pose.
- **Contact capsules** per bone (section radius plus the leaf envelope), a bounding cylinder, break data (section
  modulus, modulus of rupture) and the **cluster-group motion bounds**: per group of meshlet clusters and per mode,
  the largest distance any vertex can move per unit modal coordinate.

The same input gives the same bytes.

### Presets

| Preset | Bending modulus | Damping ratio | Notes |
|---|---|---|---|
| `shrub` | 4 GPa | 0.10 | not breakable |
| `broadleaf_tree` | 8 GPa | 0.06 | breakable |
| `conifer` | 9 GPa | 0.05 | breakable; needles: dense leaf mass, narrow flutter width |
| `grass_clump` | 1.5 GPa | 0.12 | not breakable |
| `reed` | 5 GPa | 0.08 | not breakable |
| `fern` | 1 GPa | 0.10 | not breakable; soft fronds |
| `dense_shrub` | 5 GPa | 0.12 | not breakable; heavier leaf mass than `shrub` |
| `broadleaf_sapling` | 6 GPa | 0.08 | breakable; 1-6 m |
| `palm` | 7 GPa | 0.05 | breakable; wide fronds |
| `bamboo` | 15 GPa | 0.05 | breakable; stiff, strong stems |
| `dead_tree` | 9 GPa | 0.03 | breakable; no leaf mass |
| `crop` | 2 GPa | 0.10 | not breakable; field rows |

The source names a preset by string; additional presets can be added without a format change.

The damping ratio is the plant's **linear** damping: what a small pull-and-release test measures (whole broadleaf
trees leaf-on: 0.086 ± 0.022, leaf-off 0.039 ± 0.013, Jackson et al. 2019; the `shrub` preset's 0.10 is in the leaf-on
range). Leaves add damping of their own at run time on top of it: every bone feels drag on its own velocity through the
air, in proportion to its leaf drag area, so a leafy plant rings down faster after a large push than after a small one
(the aerodynamic share grows with the motion). `zeta` in `foliage.plant` is the preset value; a leafy shrub stem
plucked 2-20 cm measures about 0.01-0.03 above it, and a 1-2 mm pluck measures the preset value.

## `foliage.plant { asset }`

Read-only. `asset` is a project-relative `.plantdyn.bin` (the cooked model) or `.plantdyn.ron` (the source; when the
cooked `.plantdyn.bin` with the same name sits beside it, that is read too).

```json
{ "method": "foliage.plant", "params": { "asset": "plants/oak.plantdyn.bin" } }
```

| Key | Meaning |
|---|---|
| `asset`, `kind` | the path asked for; `cooked` or `source` |
| `cooked` | whether the answer includes a cooked model |
| `format_version` | the file's format version |
| `preset` | the preset name |
| `bone_count`, `bones` | the bones, parent first: `parent` (null for a root), `depth`, `pivot`, `tip`, `length_m`, `radius_m`, `mass_kg`, `stiffness` (N·m/rad), `drag_area_m2`, `capsule_radius_m`, `sample` |
| `modes` | `[{ hz, zeta }]`, lowest first (empty for a source with no cooked model) |
| `mass_kg` | total mass |
| `samples`, `vertices`, `clusters`, `groups`, `cylinder`, `breakable` | the wind sample points, bound vertices, meshlet clusters, cluster groups, bounding cylinder, break flag |
| `source` | for a `.plantdyn.ron`: `mesh`, `binding` (`plant_export`, `skin`, `auto_rig`), `preset`, `bone_budget`, `modes`, `skeleton_bones`, `overrides`; null for a `.plantdyn.bin` |

Per-instance state (`entity`: tier, `q`, drift) is reported by `foliage.dynamics` when the runtime is active.

### Errors

| Code | When |
|---|---|
| `F0002` | `data.reason` `missing_param` (no `asset`) or `bad_path` (absolute, or `..`) |
| `F0003` | `data.reason` `not_found`: the file cannot be read; `not_regular`: the path is a link, directory, FIFO or device, not a regular file (refused before any read) |
| `foliage_not_a_plant` | the name ends in neither `.plantdyn.bin` nor `.plantdyn.ron`, the cooked file has no `RPDY` magic, or the source has no `format_version` |
| `foliage_rig_too_large` | more than 256 bones in the source skeleton or the cooked header |
| `foliage_unknown_preset` | the source names a preset this build does not have |
| `plantdyn_version` | another format version |
| `plantdyn_parse` | the source does not parse (syntax, a missing or unknown field) |
| `plantdyn_invalid` | a value out of range or a count that does not match; the message names it |

The cook itself also answers `foliage_no_rig` (no skeleton source yet: the auto-rig), `plantdyn_cook_input`,
`plantdyn_cook_eigen`, `plantdyn_cook_meshlets` and `plantdyn_cook_write`; these reach agents with the editor panel
and `foliage.set_plant` lanes.

## Checking a plant

1. `foliage.plant { asset }` on the cooked file: the first mode's `hz` of a tree is usually 0.2-2 Hz, a shrub's
   1-5 Hz; `zeta` of the first mode is the preset's.
2. A bone count at the budget means segments were merged; raise `bone_budget` in the source for a finer rig.
3. `bones[].mass_kg` and `stiffness` show where the plant is heavy or stiff; a branch that should sway more takes an
   override (`stiffness_scale` below 1) on its bones.

## Cooked motion-bound limits

`PlantDynamics::group_radius` evaluates `Σ_k |q_k| m_g,k`. It covers the modal coordinates alone;
static-residual loads, contact corrections and leaf flutter need their own motion terms. The cook's
containment test exercises wind, point-force and uniform modal states with joint angles up to 0.5 rad.
It does not establish containment for arbitrary large rotations.

The cooked group radius measures 2.1–3.5 times the true maximum on the tested wind states. The
spec's 2× tightness bar applies to the run-time grown sphere, which the rendering follow-up builds
from the posed bones when a bone buffer is available (ADR-11324); the cooked group radius is a
containment envelope and is not held to 2×. Do not apply the cooked radius alone to
contact-corrected poses.

## Run time: tiers and budgets

A plant entity with the `FoliageDynamics` component (`plant`: the project-relative `.plantdyn.bin`; `priority`;
`t0_only`) plays its cooked model (spec 141 § 2, § 4, ADR-10994). Without the component a mesh renders as before (a
`FoliageSway` material still sways).

- **T0** (every backend, no state): the stationary response of the lowest four modes to the field's turbulence
  (spectral synthesis, phases from the plant's position) plus the closed-form response to the events of its 64 m
  region: gust fronts (a ramp over the front's rise, then its decay), impulses (a ring-down) and the hand-off of a
  demoted T1 plant (its free decay continues).
- **T1** (GPU compute, CPU mirror): each mode advances by its exact one-step transition for the tick's force (drag
  with reconfiguration on the wind relative to the plant's own motion, so drag also damps: each bone's drag acts on
  that bone's own velocity with the wind of its sample point, so branches that sway independently are each damped;
  point forces through the
  nearest bone; the ground acceleration of the world displacement field through the participation factors). The
  bone pass composes each bone's rotation along its chain (exponential map, soft clamp at the preset's `α_max`) for
  the previous and the current tick; the vertex stage blends a vertex's bone and its parent by the cooked weight and
  interpolates between the two ticks.
- **Promotion**: contact first, then `priority`, then screen size, then distance (nearest first). Plants beyond the
  T1 distance or with `t0_only` stay T0. When the tier's T1 slots or bone budget are spent the rest stay T0 and are
  counted in `overflow_t1`.
- **Ticks**: dynamics run on the fixed simulation tick. A frame integrates the ticks that elapsed since the last
  frame, at most four; the rest are dropped and counted in `dropped_ticks`.
- **Ground waves**: roots ride and tilt with the shared world displacement field. When no displacement field is active it
  reads as zero, which changes nothing (bit-identical frames).
- **Settings**: `config/foliage.ron` v1 ([format](../../docs/formats/foliage-config.md)); a missing file is the
  defaults.

### `foliage.dynamics`

Read-only, no parameters.

```json
{ "method": "foliage.dynamics" }
```

| Key | Meaning |
|---|---|
| `tier`, `device_tier` | the tier in effect (a forced tier or the device's) and the device's own |
| `budgets` | the tier's row: `t1_plants`, `t1_modes`, `bones`, `t2_plants`, `pushers`, `grass_blades`, `trample_texels`, `trample_texel_m`, `wind_volume`, `wind_cell_m`, `wind_every_second_tick`, `gpu_ms` |
| `counts` | `t0`, `t1`, `t2`, `pushers`, `contacts`, `dropped_pushers`, `dropped_contacts`, `dropped_ticks` (total), `pass_through`, `overflow_t1`, `promoted`, `demoted`, `fading` (this frame) |
| `gpu_ms` | `measured`, then `wind`, `pushers`, `modal`, `bones`, `trample`, `bounds` in ms; each is `null` while `measured` is false (no GPU timestamps for the passes on this device or run): unmeasured, not a zero cost |
| `shadow` | `foliage_moving`, `foliage_still`, `foliage_pages` (filled by the render-bounds lane) |
| `settings` | `tier`, `forced_tier`, `budgets`, `t1_distance_m`, `t0_modes`, `field_drives_sway` |
| `field_sway` | `null` without the plugin; else `{ wind, sampled_at, tick }`: the field's mean wind `[x, z]` in m/s that `FoliageSway` materials read this frame (`null` while `field_drives_sway` is off or the app has no `WindField`), the point it was sampled at (the first camera's eye, else the field's focus) and the tick it was taken |
| `passes` | `null` without `FoliageDynamicsPlugin`; else the per-pass frame probe `{ frame, completed, update_cpu_ms, trample_cpu_ms, wind, pushers, modal, bones, contact, trample, bounds }`; `update_cpu_ms` and `trample_cpu_ms` are the CPU wall times of the last foliage update and grass trample update (the frame runs these passes on the CPU, so `gpu_ms` stays unmeasured, ADR-14860). Each pass is `{ ran, runs, items, changed }`: `completed` is the last frame whose foliage update finished (a request is served mid-frame, before the passes run, so it is usually `frame - 1`), `ran` is true when the pass ran in that frame, `runs` counts the frames it has run in, `items` is its work in its last frame (wind samples, pushers kept, modal steps, palettes posed, contact pairs, trample stamps, shadow tracks bounded) and `changed` how many changed what is drawn (palettes that differ from the drawn one, contact records, stamps, tracks with a non-zero motion bound). `trample` runs only with the terrain grass trample system |

### `foliage.set_dynamics { tier?, budgets?, t1_distance_m?, t0_modes?, field_drives_sway? }`

Edits the settings and answers `{ before, after, inserted }` (`after` has the keys of `settings` above). Inserts the
state when the app has none.

| Param | Default | Range |
|---|---|---|
| `tier` | the device's | `desktop_high`, `desktop_low`, `macos`, `steam_deck`, `ios`, `android`, `no_compute` or a project row; `null` clears the forced tier |
| `budgets` | the tier's row | an object of `t1_plants` (≤ 4194304), `t1_modes` (≤ 16), `bones` (≤ 16777216), `t2_plants` (≤ 65536), `pushers` (≤ 1024), `grass_blades` (≤ 67108864), `trample_texels` (≤ 4096); the project row of the tier in effect is written |
| `t1_distance_m` | 120 | 0..=10000 |
| `t0_modes` | 4 | 0..=4 |
| `field_drives_sway` | false | `true` feeds every `FoliageSway` material the wind field's mean at the view (10 m above the eye's ground, with shelter) instead of the scene wind |

Edits take effect on the next frame: a new tier or `t1_modes` rebuilds the T1 tables of plants already running
(the modes both counts share keep their state), and `t0_modes` caps the modes every T0 plant evaluates (0 draws
them at rest). A plant that has `FoliageDynamics` loses its `FoliageSway` stage (`FoliageSway::still`) whatever the
setting, so the modal and bone passes are the only thing that bends it.

```json
{ "method": "foliage.set_dynamics", "params": { "tier": "steam_deck", "budgets": { "t1_plants": 4096 } } }
```

### Errors (run time)

| Code | When |
|---|---|
| `F0002` | a parameter is the wrong type or out of range; `data.param` names it (`budgets.t1_modes` for a budget field) |
| `F0003` | `foliage.dynamics` in an app without `FoliageDynamicsState` (`foliage.set_dynamics` inserts it) |
| `foliage_unknown_tier` | `tier` names neither a default tier nor a project row |
| `foliage_config_version`, `foliage_config_invalid` | `config/foliage.ron` has another version, or does not parse or validate (`regia upgrade-project`, `FoliageConfig::load`) |

### Checking the run time

1. `foliage.dynamics`: `counts.t1` should be at most `budgets.t1_plants`; a non-zero `overflow_t1` means more plants
   wanted T1 than the tier holds (raise `t1_plants` or lower `t1_distance_m`).
2. `dropped_ticks` growing means frames are longer than four simulation ticks: the plants slow down rather than
   jump.
3. `foliage.set_dynamics { tier: "steam_deck" }` previews a device's budget on the desktop; `{ tier: null }` returns
   to the device's.

### Bone reconstruction workgroups

The T1 GPU pass computes each bone's previous and current local rotation once into
workgroup memory, then composes ancestors from that cache (ADR-11233). Small rigs
share a 64-thread workgroup; rigs above 64 bones use strided lanes, up to 256 bones.
The cache specializes to 2 KiB for rigs up to 64 bones, 4 KiB up to 128, and 8 KiB
up to 256, according to the bank's largest active rig. Mixed species and the last
partial group use the same bone-buffer layout. This is a scheduling change; `foliage.dynamics` and `foliage.set_dynamics` keep their contracts.
Measured pass costs and remaining acceptance work are listed in the release fragment
and the modal-runtime evidence; a successful timing recorder alone is not a budget pass.

The integration timing recorder also accepts `FOLIAGE_TIER=macos`, `desktop_low`,
`deck`, `ios`, or `android` to select spec 141 § 15.1's counts. The default remains
Desktop High. These choose a workload on the current adapter; selecting `android`
on a desktop GPU does not verify an Android device. CPU adapters keep the reduced
Deck-sized correctness workload.

## Motion bounds and shadows

A moving plant costs what it moves (spec 141 § 8, ADR-10997).

- **Cluster bounds.** When a plant loads, the run time builds a small table from its meshlet clusters and the
  cooked vertex binding: per cluster, one oriented bounding box and enclosing sphere per bone its vertices ride. From
  the bone pass's transforms each cluster's motion radius is the smaller of the oriented box's eight-corner
  displacement maximum and `|T_b(c) − c| + ‖R_b − I‖ ρ` (the GPU bounds pass `foliage_bounds.wgsl` evaluates the same
  bound per instance and cluster for the previous and current tick, ADR-11748): it contains every displaced vertex for
  any bend (contact corrections included) and stays within 2x of the true largest displacement even on thin leaf
  clusters aligned with the bone's rotation axis. A pass without the bone buffer uses the cooked group radius
  `Σ_k |q_k| m_g,k + r_contact` instead. Both add the leaf flutter amplitude and, while a ground wave runs, its local
  height and tilt. The cull grows a plant's or cluster's bound by the larger of the previous and the current tick's
  radius, so a calm plant grows by nothing. `FoliageSway` plants keep their worst-case `sway_reach`.
- **Shadows.** A plant joins the dynamic-caster class only while it moves: per cascade, its drift against the state
  that cascade's shadow pages were last drawn with (the largest of modal drift `Σ_k |q_k − q_k^drawn| m_k`, pose-radius
  change, and exact `pose_drift` for contact corrections outside `q`, plus flutter) must pass half a texel of that
  cascade. Under that its pages are kept; above it its live grown box is emitted, its pages are redrawn, and each
  cascade's drawn reference advances only once that cascade actually redrew the plant (skipped cascades retain their
  pending drift). In calm air no foliage page redraws; a contacted bush dirties only its own pages.
- **Reading it.** `render.foliage_wind` `last_frame.foliage_moving`, `foliage_still` and `foliage_pages`
  ([Foliage wind](foliage-wind.md)). The frame feeds rendered dynamics plants through `FoliageShadowDrift` on paged sun
  shadows and reports their counts here; no new error codes.

Checking: in still air `foliage_pages` stays 0 frame after frame and `foliage_still` counts the plants; push one bush
(`foliage.push`, when it lands) and `foliage_moving` is 1 while it rings down, `foliage_pages` the few pages under it.

## Brushing through plants

Every character and every physics body brushes vegetation (spec 141 § 6, ADR-11019). There is no component to add:
`regia_framework`'s `FoliageContactPlugin` offers every entity with a collider that is a character (`CharacterBody`)
or a dynamic or kinematic rigid body as a **pusher** each frame, and the run time tests it against the plants near it.

- **Proxy.** Spheres and capsules are used as they are; boxes, cylinders, cones, hulls and meshes become the enclosing
  capsule along their longest axis; a compound keeps up to four capsules from its largest children. A character with
  ragdoll bodies within 30 m of the camera pushes with up to eight limb capsules (feet first) instead of its body
  capsule. The proxy carries the body's velocity (its `Velocity`, the character's `CharacterState`, or its motion over
  the last ticks) and its mass (`CharacterBody::mass`, an explicit `Mass`, or collider volume × density).
- **Override.** `FoliageContact` (reflected, optional): `Off` (never pushes), `ProxyOnly([capsules])` (these
  entity-local capsules instead), `Strength(s)` (scales the contact force).
- **Response.** A contacted plant takes a T2 slot. It holds a per-joint correction while in contact: every tick the
  correction relaxes, then a compliant solve in joint space (8 iterations, contact points every 5 cm, at most 32 joints,
  soft joints move most) puts every contact point back outside the pusher. A joint that would pass `α_max` stops there
  and the pusher passes it (`pass_through`), as a leg passes a stem rooted in its path. When a branch leaves the
  contact (each run of single-child joints on its own, even while the pusher still holds its neighbours) its
  correction and its rate go into the plant's modes, so the branch springs back, overshoots and rings down with its
  parent and its siblings.
- **Driven and passive.** Characters, kinematic bodies and bodies with `VehicleInput` are driven: they part plants as
  far as the geometry needs whatever their mass. Other dynamic bodies are passive: they pay the plant's elastic energy
  out of their kinetic energy (a light ball is stopped by a sapling, a heavy one bends it and slows), applied as an
  `ExternalImpulse` on the next step. The reported force per pusher is capped by `|F| ≤ m |v| / 0.25 s`.
- **Budgets.** Pushers are ranked players first, then other characters, then bodies, nearest the camera first, and the
  tier's `pushers` budget keeps the first ones (`dropped_pushers` counts the rest). Contacted plants are ranked by their
  best pusher and their distance for the tier's `t2_plants` slots; a contacted plant without a slot takes the T1 modal
  contact force, or, as a T0 plant (no T1 slot, or a backend without compute), one impulse event per contact start, so
  it still deflects and rings down (`dropped_contacts`).
- **Ground waves.** The shared world displacement field (§ 5.7) is not a pusher. The contact functions take the
  plant's root frame, so once that field lands contacts are tested against the displaced pose with pushers from the
  same tick's world transforms; until then the field reads as zero and the ECS stage tests the undisplaced pose,
  which is the same thing.
- **Determinism.** `cpu_contacts` is the CPU mirror's rest-pose list for gameplay pushers (players, characters,
  vehicles): the same inputs give the same list bit for bit.
- **Wakes.** A body does not have to touch a plant to move it. While a `WindField` exists, every dynamic or kinematic
  body with a collider moving at 1 m/s or more also blows a `vehicle` wind source (a bow ahead, a wake behind) with
  the frontal area of its collider along its velocity (`regia_framework::wind_wakes`, ADR-11113; `FoliageContactPlugin`
  adds it, a server adds `WindWakePlugin`). A car passing a bush on the road sways it; see
  [Wind field](wind-field.md#automatic-wakes).
- **GPU pieces (not yet in the frame).** `FoliageContactGpu` runs the plant test on the device. It finds which pushers
  reach each plant, over a camera-centered `PusherGrid` of 2 m cells (ADR-12339), and gives the same result as
  `PusherGrid::near_capped`. `FoliageBoneContactGpu` then tests the kept pushers' capsules against each plant's bones
  under the bone pass's current pose and gives each bone its deepest contact (`BoneHit`: pusher, depth, point, normal,
  plant object space), the same result as `mirror_bone_hits` (ADR-12365). `FoliageContactForceGpu` turns those hits into
  the modal contact force, with the momentum cap per pusher, and writes it into the modal passes' per-bone contact
  input, which the next frame's first tick adds (ADR-12391; CPU mirror `mirror_bone_forces`). With several pushers on
  one bone, each bone pushes only on its deepest pusher's account, where the CPU path sums every pusher's force.
  Each of the three passes can time itself on the GPU (`enable_timestamps`, then `pass_ms`, ADR-12422).
  `FoliageModalGpu::add_plant_state` applies a branch's release to a GPU-resident modal bank,
  as `ModalBank::add_plant_state` does on the CPU. The frame still runs contact on the CPU, so `foliage.contacts` and
  `foliage.push` report the CPU path.

### `foliage.contacts { debug? }`

Read-only.

| Key | Meaning |
|---|---|
| `tick` | the simulation tick of the last integrated tick |
| `counts` | `pushers`, `contacts` (pusher-plant pairs), `dropped_pushers`, `dropped_contacts`, `t2`, `pass_through` |
| `ranked` | the kept pushers' keys (entity bits, or a synthetic pusher's id), in rank order |
| `contacts` | `[{ pusher, plant, bone, depth_m, force_n, point, tier }]`: `tier` 2 (the T2 solve), 1 (the T1 modal force) or 0 (a T0 impulse event; `force_n` is the impulse × tick rate) |
| `cpu_contacts` | the CPU mirror's rest-pose contacts of gameplay pushers (same keys, `force_n` zero) |
| `reactions` | `[{ pusher, force_n, energy_j, velocity_change }]`: the plants' reaction on each pusher, the energy a passive pusher paid and the velocity change it takes |
| `synthetic` | `[{ id, ticks_left }]` of `foliage.push` pushers |
| `debug` (with `debug: true`) | `[{ plant, residual_m, joints: [{ bone, correction_rad, at_alpha_max }] }]` per T2 plant: the `contact` debug data |

### `foliage.push { position, radius?, half_height?, velocity?, mass?, ticks?, drive?, rank?, strength? }`

Play. Adds a synthetic pusher that moves at `velocity` for `ticks` simulation ticks and answers `{ id, ticks, alive }`.

| Param | Default | Range |
|---|---|---|
| `position` | required | `[x, y, z]`, meters (the center) |
| `radius` | 0.3 | 0.01..=10 m |
| `half_height` | 0 (a sphere) | 0..=10 m, a vertical capsule's half segment |
| `velocity` | `[0, 0, 0]` | each component within 100 m/s |
| `mass` | 70 | 0.01..=1e6 kg |
| `ticks` | 60 | 1..=3600 |
| `drive` | `driven` | `driven`, `passive` |
| `rank` | `player` | `player`, `character`, `body` |
| `strength` | 1 | 0..=10 |

### Errors (contact)

| Code | When |
|---|---|
| `F0002` | a parameter is missing, the wrong type or out of range; `data.param` names it |
| `F0003` | the app has no foliage run time (`FoliageDynamicsPlugin`) |
| `foliage_push_limit` | 64 synthetic pushers are alive |

### Script: walk a capsule through a shrub row

Run against a level with `FoliageDynamics` plants near the origin (for example a row along x at z = 0). The pusher is a
1.8 m character capsule walking at 1.5 m/s.

```json
{ "method": "play.pause" }
{ "method": "foliage.set_dynamics", "params": { "tier": "desktop_high" } }
{ "method": "foliage.push", "params": { "position": [-3.0, 0.9, 0.0], "radius": 0.3, "half_height": 0.6,
  "velocity": [1.5, 0.0, 0.0], "mass": 70.0, "ticks": 240 } }
{ "method": "play.step", "params": { "frames": 120 } }
{ "method": "foliage.contacts", "params": { "debug": true } }
{ "method": "seeing.screenshot" }
{ "method": "play.step", "params": { "frames": 180 } }
{ "method": "foliage.dynamics" }
{ "method": "seeing.screenshot" }
```

`play.step` advances the paused app by frames; at the default fixed tick (60 Hz, one tick per frame) 120 frames walk
the capsule from x = −3 m to x = 0.

Checks:

1. `foliage.contacts` lists the pusher in `ranked`, `contacts` with `tier: 2` for the plants it overlaps, and each
   `debug[].residual_m` at or under 0.01 (every contact point within 1 cm of the capsule's surface).
2. A plant rooted on the path shows `at_alpha_max: true` joints and `counts.pass_through` above 0.
3. After `ticks_left` reaches 0 (the pusher is gone from `synthetic`), `foliage.dynamics` `counts.contacts` returns to
   0 and the plants ring down: the second `seeing.screenshot` shows the stems back at rest.
4. `foliage.set_dynamics { budgets: { t2_plants: 0 } }` and the same walk: the contacts read `tier: 1` and
   `counts.dropped_contacts` counts them; with `t1_plants: 0` too they read `tier: 0` (impulse events), and the plants
   still move.

### The showcase stand (`--foliage-dynamics`)

The showcase sample adopts the run time behind an opt-in switch: `showcase --foliage-dynamics` (or
`Options { foliage_dynamics: true, .. }` on `build_headless_app`) adds `FoliageDynamicsPlugin` and
`FoliageContactPlugin` and stands six five-stem shrubs in a row along x at the manifest camera's target, on the
terrain. The entities carry `StandShrub { index }` and are named `stand-0` to `stand-5`; each is the exact rigid-stem
model (`rigid_stem_plant`), so the scene needs no cooked `.plantdyn.bin`. Off (the default), the showcase is unchanged:
no foliage run time, no grass trample and no stand.

The grass trample field is centered on the first camera (a ±32 m window at the desktop tier), so a script that checks
`foliage.trample` along a walk first moves the camera beside the stand:

```json
{ "method": "scene.query_entities", "params": { "component": "StandShrub" } }
{ "method": "scene.query_entities", "params": { "component": "Camera" } }
{ "method": "scene.set_property", "params": { "entity": 4294967301, "component": "Transform",
  "path": "translation.z", "value": -107.0 } }
{ "method": "foliage.push", "params": { "position": [0.67, 37.9, -102.0], "radius": 0.3, "half_height": 0.6,
  "velocity": [0.0, 0.0, 1.5], "mass": 70.0, "ticks": 160 } }
{ "method": "play.step", "params": { "frames": 4 } }
{ "method": "foliage.contacts", "params": { "debug": true } }
{ "method": "foliage.trample", "params": { "center": [0.67, -100.0], "radius": 0.5, "class": "lawn" } }
```

The entity id, the heights and the x of the path come from the script's own reads (the camera entity, `stand-2`'s
`Transform` and the ground under it); the values above are only an example.
`samples/showcase/tests/foliage_dynamics_agent.rs` runs this walk through `stand-2` and checks the bend (joint
corrections), the 1 cm residual, the release (no contacts, no synthetic pusher) and the trail (a lawn recovers within
4 s, a tall grass still lies bent, the stamp's tick persists until `foliage.clear_trample`).

## Motion vectors and no popping

Dynamics plants keep their motion exact and never pop (spec 141 § 8.3, § 8.4, ADR-11037).

- **Motion vectors.** A plant draws through its joint palette, and the velocity pass skins it with this frame's
  palette and the one it drew last frame. The vector at a pixel is therefore the motion of the surface between the
  two drawn poses: the previous frame's interpolated ticks for T1, the previous frame's closed form (and wind) for
  T0. Temporal AA and upscalers reproject swaying foliage without ghosting.
- **Tier changes fade.** A promoted plant starts T1 from T0's closed form (position and velocity per mode); a demoted
  plant hands its T1 decay to T0 (`T0Event::Handoff`), so the lowest modes carry on. What still differs (the higher
  modes, the static residual) fades over 0.5 s: the switch frame shows exactly the old pose, and the plant keeps
  moving at the old tier's speed into the fade, so neither its position nor its velocity jumps (ADR-11058).
  `counts.fading` in `foliage.dynamics` counts the plants fading this frame; a host sets the length with
  `FoliageDynamicsRuntime::set_tier_fade_s` (0 switches at once).
- **LODs share one skeleton.** All LODs of a plant use the palette of the one plant entity. Bind each lower LOD with
  `bind_plant_lod_mesh(&mut lod, &lod0)` after `bind_plant_mesh(&mut lod0, &model)`: each LOD vertex takes the skin
  weights of the LOD 0 surface point nearest it, so a LOD switch does not change the motion.
- **Distance.** Motion does not stop at a distance: past the T1 distance plants stay T0.

Checking: switch a swaying plant between tiers (`FoliageDynamics.t0_only`, or `foliage.set_dynamics
{ t1_distance_m }`). `counts.demoted` (or `promoted`) is 1 on that frame, and `counts.fading` is 1 for the next 0.5 s,
then 0. A screenshot pair across the switch (`wait_until` a frame, `expect` the image) shows no jump. No new error
codes.

## Weather: shelter, rain, snow and storm breaks

The weather loads plants, terrain and buildings shelter the wind, and storms break branches (spec 141 § 5.3, § 6.6,
§ 10, ADR-11116).

- **Shelter.** Put a `ShelterInputs` resource next to the `WindField`: the terrain heights (`HeightGrid`), the world
  geometry's top heights (`HeightGrid::raise_box` per spec 121 volume, 2 m cells) and the canopy (`CanopyMap::add_plant`
  per scatter or placed plant, 4 m cells). `rebuild_wind_shelter` builds the table on a background thread and installs
  it; bump `ShelterInputs::generation` after an edit and it rebuilds (frames never wait). Behind a 10 m wall the wind
  is about 0.35 of the free stream out to 5 wall heights and back to 0.8 by 15; a hilltop is faster (up to 1.6×); a
  clearing is windier than the forest floor. `wind.field` reports `layers.shelter` (`at_focus`, `wake_at_focus`,
  `maps`, `table`, `canopy`, `generation`, `ground_at_focus_m`); `wind.sample` reads the sheltered mirror.
- **Rain weight.** A wet `SurfaceWeather` (`wetness`) adds a water film to the leaves: every mode's frequency falls
  (within 2 % of a re-cook with the added mass) and the plant droops.
- **Snow load.** `SurfaceWeather::snow_depth_m` settles on the upward-facing leaf and branch area (up to what the
  preset holds) and droops the plant to its static solve. When a bone's bend or stress passes the preset's threshold,
  its subtree sheds: the load resets and the plant springs up through its modes. Each shed is a
  `FoliageWeatherEvent::SnowShed` (world position, kg) for the VFX burst.
- **Storm breaks.** A breakable preset (`broadleaf_tree`, `conifer`) breaks the first joint whose bending stress passes
  the modulus of rupture times the plant's seeded flaw factor (0.6-1.0): the same joint at the same tick on every run
  and on the server. The subtree is hidden in the plant and queued as `FoliageWeatherEvent::Break`; the host spawns it
  with `regia_framework::foliage_breaks::spawn_break_debris` as a free debris body with the subtree's cooked mass;
  `FoliageWeatherPlugin` does it every frame (and plays the `foliage_snow_shed` effect at each shed when the VFX
  library has one), counting what it did in `FoliageWeatherTotals`. In networked play only the server decides
  breaks: on a client the plugin turns local break decisions off before the first foliage tick of every frame, and
  each plant's hidden bones become exactly the list the server replicates (`FoliageDynamicsRuntime::hidden_bones`
  matches the server's).
- **Rustle.** The ambience bed's rustle layer follows the canopy wind at the listener from the field's mirror, so a
  gust front is heard arriving through the trees.

### `foliage.break { entity, bone }` (play)

Breaks bone `bone` of plant `entity` now, whatever its stress or preset. Returns `{ entity, bone, tick, bones,
mass_kg, centroid }` (the hidden subtree, its cooked mass and rest center of mass) and queues the break event.

```json
{ "method": "foliage.break", "params": { "entity": 4294967301, "bone": 5 } }
```

| Code | When |
|---|---|
| `F0002` | `entity` is not an entity id, or `bone` is not an integer in 0..=255 (the message names it) |
| `F0003` | the app has no foliage run time (add `FoliageDynamicsPlugin`) |
| `foliage_not_a_plant` | the entity is not a foliage dynamics plant this frame |
| `foliage_unknown_bone` | the plant has no such bone, or it has already broken off |

Checking: `foliage.break` a lateral, then `wait_until` a frame and screenshot: the branch is gone from the plant.
`wind.field` after a terrain edit shows the new `layers.shelter.generation` once the rebuild lands.

Known limits: the GPU modal pass does not read rain and snow loads yet (weather-loaded plants droop on the CPU mirror
the run time uses for T1); T0 plants do not droop; sheds and breaks run for T1 plants; gaps between buildings are not
channelled.

The standalone bone contact pass dispatches one invocation per bone through a cached plant-owner map
(ADR-12463). `set_frames` rebuilds the map when bone bases, species or plant order change. A bone outside
every uploaded range keeps its prior hit; the last uploaded plant owns a shared bone. The existing
`foliage.contacts` and `foliage.push` methods continue to observe the frame's CPU path.
