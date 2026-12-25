# 141 — Foliage dynamics: coupled plant motion, a travelling wind field, and contact with every body

Status: proposed (ADR-10904). Supersedes the *motion* half of spec 88 (§ 2.1 scene wind as the only wind, § 2.2 and
§ 2.6 sway as the only plant motion); spec 88's dynamic-caster shadow class (§ 2.3, ADR-2028), the grass shadow
stage (§ 2.4) and the adopters (§ 2.5) stay in force and are extended here (§ 8). Owner request 2026-11-25: foliage
motion at the level of the newest commercial systems, and "a character must be able to physically interact with
vegetation (move when brushed up against)". Plan slot: v0.9 build changes after v0.8.0 (briefs `v09-foliage-*`, § 19);
the new file families land in batch 4 (O-FMT4, new families only, freeze 01-10). Crates: `regia_render` (GPU
passes, bounds, shadows, motion vectors), `regia_scene` (wind field resource and CPU mirror), `regia_physics`
(pusher proxies), `regia_framework` (character feedback), `regia_terrain` (grass, scatter), `regia_asset_pipeline`
(auto-rig, modal cook), `regia_audio` (rustle), `regia_ai` (disturbance), `regia_vfx` (weather, sources),
`regia_editor` (panel, painting, debug views), `regia_agent` (surface). Written from public papers and textbooks
(§ 17); no engine source was read. Spec numbers measured by the prototype `crates/regia_render/examples/
foliage_modal_cost.rs` are marked *measured*; the rest are targets.

## 1. Purpose and requirements

Today (built): one global 2D wind vector (`SceneWind`, spec 99 § 3.3); a stateless vertex sway per material
(`FoliageSway`, Classic or Natural style, spec 88); grass blades with their own sway and a closed-form wake of fast
bodies (ADR-1497, ADR-1502); a CPU rigid lean of whole trees from wakes (`SwayField`, ADR-1503). Nothing a character
does moves a bush, a branch never responds to its parent, and the cull and shadow code pads every swaying instance by
its worst case (`sway_reach`, spec 98 § 8d).

The newest commercial foliage system documented publicly (its public pages, read for behavior only) simulates one
spring per bone of a skinned plant on the GPU, with drag sway and vortex-shedding flutter, a global wind with a 2D
noise texture, point forces and push capsules, and promotes a touched plant to its own state. Its documentation
states these limits: bones are independent springs (no parent-child coupling); the skeleton must be imported (it
cannot be made in its editor); a shader-model gate below which plants do not move; no named gust or turbulence
model; sheltering only as a per-asset density; nothing documented on shadows or motion vectors; experimental status.
This spec's requirements are written against each of those limits; Regia's public text never claims an advantage
(no "first", "only" or "better than").

| # | Requirement | Section |
|---|---|---|
| R1 | Coupled branch dynamics: a parent's motion drives its children and a child's load reaches its parent | § 3, § 4 |
| R2 | Every platform moves plants (no feature-level gate; wgpu compute where present, a stateless tier everywhere) | § 4.5, § 16 |
| R3 | The cheapest tier still reacts to gusts, forces and contact | § 4.5 |
| R4 | A 3D wind field with travelling gust fronts, turbulence, sheltering and local sources, tied to weather and sea | § 5 |
| R5 | Deterministic and seeded; a CPU mirror answers gameplay queries | § 5.6, § 13 |
| R6 | Every character and physics body brushes vegetation from its existing colliders, no per-actor setup | § 6 (owner priority) |
| R7 | Two-way feedback: resistance, rustle audio, a disturbance signal for stealth and AI | § 6.5-6.7 |
| R8 | Grass at scale in the same field, with trampling trails that recover | § 7 |
| R9 | Exact motion bounds per cluster, shadow refresh only for moving pages, exact motion vectors, no popping | § 8 |
| R10 | Skeleton from any static plant mesh in the editor, presets, painting, live tuning, debug views, agent surface | § 9, § 12 |
| R11 | Rain weight, snow load, storm breaks through the destruction system, rustle from the same field | § 10 |
| R12 | Existing projects keep working; `FoliageSway` stays; new formats are new families | § 11 |
| R13 | Foliage and grass consume the shared world displacement field (ground waves), not a mechanism of their own | § 5.7 |

## 2. Overview

Each plant species is cooked once into a **modal model**: its branch skeleton, the per-bone mass, stiffness, drag area
and centre of pressure, and the lowest `K` vibration modes of the whole coupled hierarchy (§ 3). At run time a plant
instance is in one of three tiers:

| Tier | State per instance | What moves it | Where it runs |
|---|---|---|---|
| **T0 analytic** | none (stateless) | closed-form stochastic response to the field statistics plus the analytic response to events in a small ring (gust fronts, impulses, contacts) | vertex stage, every platform |
| **T1 modal** | `K` modal coordinates and velocities (`2K` floats) plus a flutter phase | exact one-step integration of every mode under drag, gravity loads, point forces and contact forces | GPU compute (wgpu), CPU fallback |
| **T2 contact** | T1 state plus per-bone local corrections for up to 32 contacted bones | T1 plus a compliant position solve against the pusher shapes; on release the correction returns to the modes | GPU compute |

Promotion is by priority (contact first, then screen size, then distance) under per-tier slot budgets (§ 15); a plant
leaving a tier cross-fades (§ 8.4). Every frame, in order: the **wind pass** refreshes the camera wind volume (§ 5),
the **pusher pass** bins the frame's body proxies (§ 6.1), the **modal pass** advances T1 and T2 states by the number
of fixed simulation ticks that elapsed (§ 4.1), the **trample pass** stamps grass contacts (§ 7.2), the **bounds pass**
writes each moving instance's per-cluster-group motion radius (§ 8.1), and the vertex stages read the states.

## 3. The plant model (cook time)

### 3.1 Skeleton

A plant's skeleton comes from, in order of preference: (a) the plant export's own skeleton (spec 68; the export's
branch axes become bones, the `_WIND` and `_WIND_PIVOT` attributes of layout 1 become the vertex binding, exact);
(b) a glTF skin on the imported mesh; (c) the **auto-rig** (§ 9.1) of any static mesh. A bone is one branch segment
with a pivot, a rest direction and a parent; segments of a branch are split so no bone is longer than a quarter of its
branch (a bending branch needs at least four segments for its second mode). Limits: 256 bones per plant (the
existing `MAX_JOINTS_PER_SKIN`), default bone budget 64; leaves are not bones (they flutter, § 4.2).

Vertex binding: one bone index and one weight to the bone's parent (a two-influence blend), so a vertex on a joint
bends smoothly. 16-bit bone index plus an 8-bit weight per vertex, in a stream beside the existing vertex streams
(not a change to the mesh format: the cooked `.plantdyn.bin` holds it, § 11.2).

### 3.2 Physical properties per bone

From the geometry and a preset (§ 9.2): wood density `ρ_w` and bending modulus `E` (green wood, 4-12 GPa by preset);
the section radius `r` from the mesh (ring radius of the branch tube, or the convex radius of the bone's vertex set);
mass `m = ρ_w π r² L` plus the attached leaf mass (`leaf areal density × leaf area`), lumped at the bone's midpoint;
bending stiffness of the joint at the base of bone `b` from the series compliance of the two half-segments that meet
there, `1/k_b = L_p / (2 E I_p) + L_b / (2 E I_b)` (parent `p`; a root or a lateral clamped into its parent keeps only
its own half, `k = 2 E I_b / L_b`), with `I = π r⁴ / 4`. This bar-chain rule matters: the naive `k = E I / L` at every
joint is 6 % low on the first three frequencies of a 16-bone cantilever, the rule above is within 0.25 % (*measured*,
§ 15.3). Drag area `A_d` = the bone's projected area plus its leaves' (leaf cards are
weighted by the cosine of their normal to the bone's mean wind plane); the **centre of pressure** = the
area-weighted centroid of that geometry; the **damping ratio** `ζ` from the preset (field-measured trees: 0.03 to
0.15, § 17; broadleaf trees pulled and released: leaf-on 0.086 ± 0.022, leaf-off 0.039 ± 0.013, Jackson et al. 2019).
`ζ` is the plant's linear (small-amplitude) damping, as those pull-and-release fits measure it; the per-bone leaf drag
(§ 4.2) adds an amplitude-dependent aerodynamic share on top (ADR-11096). Every value can be overridden per bone group in the editor (§ 9.3).

### 3.3 Modal analysis

Coordinates: two bending angles per joint (about the two axes perpendicular to the rest bone), so a plant with `B`
bones has `n = 2B` degrees of freedom; torsion is ignored (small for branches, out of scope). The linearized system
about the rest pose (gravity sag included in the rest pose, § 10.2) is `M θ̈ + C θ̇ + K θ = f`, where `K` is block
diagonal (joint springs) and the mass matrix `M = Jᵀ m J` couples parents and children through the joint Jacobian
`J` of every bone's centre of mass. The cook solves the generalized symmetric eigenproblem `K φ = ω² M φ` (Cholesky
reduction of `M`, Householder tridiagonalization, implicit QL; dense, ≤ 512 × 512, original code following Golub and
Van Loan) and keeps the lowest `K_max = 16` modes, mass-normalized (`φᵀ M φ = 1`). Each mode is coupled by
construction: a mode shape moves the parent and its children together, which is R1.

Cooked per species, per mode `k`: `ω_k`, `ζ_k` (Rayleigh-style per-mode damping from the preset), the **angle shape**
`φ_k(b) ∈ R²` per bone, the **displacement shape** `d_k(b) ∈ R³` of each bone's tip (`J φ_k`), the **wind projection**
`W_k,s ∈ R³` for `S ≤ 4` wind sample points (the bones are lumped to the sample point nearest their centre of
pressure: root, mid trunk, lower crown, upper crown; the wind-projection-basis idea, § 17), and the **static
residual** of the truncated modes (`K⁻¹ − Σ φ φᵀ/ω²` applied to a unit load along each axis at each sample point,
stored per bone as a 2 × 3 angle matrix per sample point) so the displayed pose is right with few modes
(mode-acceleration method: the pose is `Σ φ_k q_k + Σ_s R_b,s F_s`). The residual is not optional: on a 20-bone test
tree, 8 modes alone miss a child tip's response to a step load on the trunk by 13.7 % RMS and 8 modes plus the residual
by 1.2 % (*measured*, § 15.3). Cook time *target*: ≤ 50 ms for 256 bones on one
desktop core (a 512² dense eigenproblem is about 10⁸ flops).

### 3.4 Contact hull and break data

Per bone a capsule (the bone segment, radius = section radius plus the leaf envelope radius of the leaves it
carries); per plant a bounding cylinder. For breakable presets, per bone the section modulus `S = π r³ / 4` and the
modulus of rupture of the preset (§ 10.3).

## 4. Runtime dynamics

### 4.1 Time stepping

Dynamics advance on the engine's fixed simulation tick (`FixedUpdate`, 60 Hz default, ADR-870), not on the render
frame: a frame integrates the ticks that elapsed since the last frame (at most 4; more are dropped and counted), and
the vertex stage draws the state interpolated between the last two ticks by the frame's tick fraction. Each mode
advances by its **exact one-step transition** for a force held over the tick (zero-order hold): `[q, q̇] ← A_k [q, q̇]
+ B_k f`, with the 2 × 2 `A_k` and the 2-vector `B_k` precomputed per species, mode and tick length on the CPU. State is stored mode-major and plants are
dispatched sorted by species (§ 15.3 measures why). The
step is unconditionally stable at any `ω dt` (the prototype integrates 16 modes up to 9 Hz at 60 Hz), and the CPU
mirror reproduces it (*measured*: § 15.3).

### 4.2 Forces

For each wind sample point `s` of an instance, with `u_s` the field velocity there (§ 5) and `v_s` the plant's own
velocity at that point (`Σ_k W_k,s q̇_k`, so the drag also damps: aerodynamic damping):

- **Drag** with reconfiguration: `F_s = ½ ρ_air C_d A_s |u_s − v_s|^(1+β) (u_s − v_s) / U_ref^β`, where `β ∈ [−1, 0]`
  is the preset's reconfiguration exponent (leaves streamline in strong wind, so drag grows slower than `U²`) and
  `U_ref = 1 m/s`.
- **Generalized force** of mode `k`: `f_k = Σ_s W_k,s · F_s` plus the static residual's contribution to the
  displayed pose.
- **Flutter** (leaves and needles): not a mode. Each instance carries a flutter phase `ψ` advanced every tick by
  `2π f_fl dt`, with the shedding frequency `f_fl = St · |u_crown| / w_leaf` (Strouhal number `St ≈ 0.2`, leaf width
  `w_leaf` from the preset), clamped to 2-14 Hz; the leaf vertices oscillate about their bone by
  `a_fl · I_u · sin(ψ + hash(vertex))`, with `I_u` the local turbulence intensity. Accumulating the phase (rather
  than `sin(2π f t)`) keeps the motion continuous when the wind speed changes.
- **Point forces** (§ 5.5 sources applied as forces rather than as wind, for impulses such as a blast): a force at a
  world point is projected through the bone displacement shapes of the nearest bone.
- **Contact forces** (§ 6.3).
- **Gravity loads** (rain, snow, § 10).

### 4.3 Large deflection

The modal coordinates are small-angle, but the reconstruction is not: each bone's rotation is the composition along
its chain of rotations by its accumulated angles `α(b) = Σ_k φ_k(b) q_k + Σ_s R_b,s F_s` (the modes plus the
static residual of § 3.3; axis-angle, the exponential map), so bones
keep their length and a strongly bent branch arcs instead of stretching. Amplitude limiting: `|α(b)|` is softly
clamped by `α_max tanh(|α|/α_max)` (preset, default 1.2 rad), the plant's stiffening under large bend.

### 4.4 Reconstruction and the vertex stage

The **bone pass** writes, per T1/T2 instance and bone, a rotation (quaternion) and a translation for the current and
the previous tick (two `vec4` per bone per tick); the vertex stage blends a vertex's bone and parent by the cooked
weight and interpolates between ticks. The visibility-buffer path reads the same buffers (a cluster keeps its
meshlets; plants are not "skinned" draws, so they do not fall into `SwaySkip::Other`, spec 98 § 8d). For plants whose
bone count is small (≤ 16) the vertex stage may instead rebuild the bones from `q` directly (no bone buffer); the
choice is per tier (§ 15).

### 4.5 T0: the stateless analytic tier

T0 needs no compute and no per-instance memory, so it runs on every backend including ones without compute (R2). It is
the sum of:

1. **Stationary response.** Each of the lowest `K_0 ≤ 4` modes is driven by the field's turbulence spectrum seen
   through the mode's transfer function `H_k(ω) = 1 / (ω_k² − ω² + 2iζ_k ω_k ω)`; the response is synthesized as
   `q_k(t) = Σ_j a_k,j cos(ω_j t + ϕ_j(x))` over 4-6 fixed frequencies per mode with amplitudes from `|H_k(ω_j)|²
   S_u(ω_j)` (spectral synthesis of a stochastic modal response; § 17). The spectrum `S_u` scales with the local mean
   speed and turbulence intensity read from the field's coarse level or the analytic mean (§ 5.2). Phases come from
   the instance position, so neighbours move out of step.
2. **Event response.** The field publishes a ring of up to 16 recent **events** per region (a 64 m cell): gust fronts
   (§ 5.4), impulses (§ 5.5) and contact releases (§ 6.4). A second-order system's response to a step or an impulse
   has a closed form (`1 − e^(−ζωt)(cos ω_d t + ζω/ω_d sin ω_d t)` and `e^(−ζωt) sin(ω_d t)/ω_d`), so a T0 plant
   evaluates, for each event in its region, the response of each of its `K_0` modes at its own arrival time
   (`t − t_event − distance / front speed`). A gust front therefore bends a T0 tree as it passes and the tree rings
   down; a blast pushes and releases it; a T1 plant demoted while ringing hands its decay over as an event.
3. **Contact in T0.** A contact on a T0 plant promotes it (contacts have the top priority). When the T2 budget is
   full, the contact is applied as an impulse event at the plant (part 2), so even the cheapest path visibly reacts
   (R3). On a backend without compute, contacts reach T0 plants as impulse events from the CPU pusher list.

T0 is also the far-field motion (beyond the T1 distance) and the motion of far cards and impostors: the card's vertex
stage leans it about its base by the plant's first-mode deflection, so motion never stops at a distance (§ 8.4).

## 5. The wind field

### 5.1 Layers

The field is a pure function `u(x, t)` evaluated in layers, each deterministic from the world seed, the weather
state, the source list and the simulation tick:

1. **Mean**: `SceneWind::mean_m_per_s` (spec 99; the weather driver, or `Manual`), the 10 m reference wind. The sea
   reads the same mean (`sea_wind_of`, spec 100 § 3), so waves and trees agree.
2. **Boundary-layer profile**: the log law `u(z) = u_10 ln(z/z_0) / ln(10/z_0)` above the canopy, with the roughness
   length `z_0` from a coarse roughness map (water 0.0002 m, grass 0.03 m, crops 0.1 m, forest 1 m; from the terrain
   material classes and the scatter density), and the exponential canopy profile `u(z) = u(h) e^(a(z/h − 1))`
   inside a canopy of height `h` (attenuation `a ≈ 2.5` by default, from canopy density).
3. **Sheltering** (§ 5.3): a scalar `s ∈ [0.1, 1]` that scales the mean and a wake factor that raises turbulence.
4. **Turbulence**: three octaves of divergence-free noise (curl of a hashed value-noise potential) with octave
   weights from a Kaimal-shaped spectrum for the local `u_10` and height, advected with the local mean wind (the
   frozen-turbulence hypothesis: patterns travel downwind) and slowly evolving (a time axis in the noise at 1/10 of
   the advection rate). Intensity `I_u` from the weather's gustiness (default 0.15 open land, 0.3 in storms).
5. **Gust fronts** (§ 5.4).
6. **Local sources** (§ 5.5).

### 5.2 Representation

- **Near volume**: a camera-centred grid of velocity (`rgba16float`: `u.xyz` and turbulence intensity), re-centred in
  whole cells (a clipmap: only the new slab is refilled when the camera crosses a cell). Desktop High 128 × 32 × 128
  cells of 2 m (256 m × 64 m × 256 m); smaller grids on lower tiers (§ 15). It is refilled every simulation tick by
  one compute pass (*measured* cost, § 15.3), or every second tick with linear time interpolation on tiers that ask for
  it.
- **Coarse level**: the same function at 16 m over 2 km, refreshed at 4 Hz; read by T0 and by grass beyond the near
  volume.
- **Analytic evaluation** everywhere else and on backends without compute: T0 vertex stages evaluate layers 1, 2, 5
  analytically (cheap) and read the coarse level when present.

### 5.3 Sheltering

- **Terrain**: for each coarse cell and each of 16 wind-direction sectors, the cook (and a background job after a
  terrain edit) stores the upwind obstruction: the largest `(h_upwind − z) / d` over sample distances `d` of 10-320 m.
  The run time interpolates the two sectors around the current mean direction. The reduction follows measured
  windbreak curves: speed falls to about 0.4 of free stream at 3-5 obstacle heights `H` downwind and recovers to 0.8
  by about 15 `H` (§ 17); turbulence intensity in the wake is raised by up to 1.5×. A hilltop speeds the wind up by
  the low-hill relation `Δu/u ≈ 2 h_hill / L_half` (capped at 1.6×).
- **Buildings and world geometry**: the same obstruction scan over a height map of the world geometry (spec 121's
  volumes rasterized to their top height at 2 m, rebuilt when the geometry changes), so a street behind a wall is
  calm and a gap between buildings channels (a speed-up factor where two obstructions bound a gap narrower than
  2 `H`).
- **Canopy**: the canopy profile (§ 5.1 layer 2) from a canopy height and density map rasterized from scatter and
  placed plants at 4 m; a clearing is windier than the forest floor around it.

### 5.4 Gust fronts

Gusts are **discrete travelling events**, not a global multiplier. The weather system draws them from a seeded Poisson
process (rate and amplitude from the gustiness and the mean speed): each gust has a spawn tick, a spawn line upwind
of the play area, a direction (the mean direction veered by up to ±20°), a lateral extent (a Gaussian of 100-400 m), a
rise length (10-20 m), a decay length (40-80 m), an amplitude (gust factor 1.2-1.8, storms higher), and a travel speed
(1.0-1.2 × the mean at 10 m). A point's gust contribution is a closed function of its position along and across the
front at tick `t`, so the front is seen sweeping across a field of grass, then the trees, then the next valley — and
sheltering applies to it (a front passes over a sheltered hollow with less effect). The active gusts (at most 8 per
region) are part of the replicated weather state (§ 13).

### 5.5 Local sources

`WindSource` (an ECS component; scenes save it through reflection, no new file format):

| Kind | Model | Defaults |
|---|---|---|
| `Blast` | a radial front from the point at a front speed (default 60 m/s, a visual compromise; the true shock is too fast to see), the wind behind the front a Friedlander-shaped pulse (positive phase then a weaker reverse), amplitude by scaled distance `R / W^(1/3)` | from `vfx.blast_gust` and every destruction event with energy |
| `Rotor` | momentum-theory downwash `v_i = sqrt(T / (2 ρ A))` in the rotor column, becoming a radial wall jet at the ground that decays with radius | thrust from the vehicle's mass when hovering |
| `Vehicle` | a moving body's wake: a pushed-air bow ahead and a turbulent wake behind, from speed and frontal area (the closed-form wake of ADR-1502 generalized to 3D) | every rigid body above 1 m/s with a collider, automatically (§ 6.1) |
| `Directional` | a box or cone of constant velocity with a soft edge (a fan, a vent, a VFX push) | |
| `Swirl` | a vortex (Rankine profile) about an axis | |
| `Radial` | a radial push or pull with falloff | |

Limits per tier (§ 15); excess sources are dropped by priority (gameplay-tagged first, then strength over distance)
and counted. A source also exists as a **point force** for impulses that should not wait for the field (§ 4.2).

### 5.6 CPU mirror and gameplay queries

`WindField::sample(position, tick) -> WindSample { velocity, turbulence, gusting }` evaluates the same layers in
`f32` with a fixed evaluation order (the shelter map and roughness map have CPU copies). Uses: cover and stealth
logic, projectiles and particles that want wind (`WindDrag`, ADR-3348, and cloth, ADR-2884, read it instead of the
global vector), audio (§ 6.6), AI (§ 6.7), and the breaks of gameplay-relevant plants (§ 10.3). *Target* ≤ 2 µs per
sample on the Deck.

### 5.7 The shared world displacement field (ground waves)

Owner 2026-11-25: a game's ground waves (a seismic pulse sent out from a point, as one game's design uses) move
terrain, water, lava, scatter, foliage and grass together through **one** deterministic world displacement field,
evaluated from per-wave parameters (centre, start tick, speed, radial profile, decay, maximum height) with a CPU
mirror that is bit-identical across x86 and ARM (owner design note of 2026-11-25). Foliage has
no mechanism of its own; it is a consumer of that field:

- **Ride and tilt.** A plant's root follows the field's displacement `D(x_root, t)`, and its rest frame tilts with the
  displaced ground normal (the field's analytic gradient), so trunks stay rooted on a moving slope.
- **Base excitation.** The ground's acceleration `a_g = ∂²D/∂t²` (analytic from the wave profile) drives every mode
  through its modal participation factor `Γ_k = φ_kᵀ M r` (`r` the rigid-body influence vector of a base translation,
  cooked per mode and axis beside the wind projections): `f_k += −Γ_k · a_g`. Plants therefore whip and ring down as a
  wave passes, with the same coupled modes as wind and contact; T0 receives each wave as an event and evaluates the
  closed-form response to its analytic ground motion.
- **Grass** lifts with the ground and leans with the displaced normal, and its single-mode response takes the same
  base excitation.
- **Bounds, shadows and motion vectors** include the displacement (§ 8): cluster radii grow by the wave's local
  height while a wave runs, and the previous tick's displacement feeds the velocity pass.
- Permanent results (a crater) are terrain edits as today; the plants on them re-root on the next terrain patch.

Until the field exists, the foliage passes read a zero field through the same interface, so nothing waits on it.

## 6. Character and body interaction (owner priority)

### 6.1 Pushers come from existing colliders

Every entity with a collider that is either a **character** (`CharacterBody`, spec 93) or a **dynamic or kinematic
rigid body**, moving faster than 0.05 m/s or within 1 m of vegetation at rest, is a **pusher**: no component to add,
no per-actor setup. Its proxy is derived from its collider once (and when the collider changes):

| Collider | Proxy |
|---|---|
| Sphere, Capsule | itself |
| Box, Cylinder, Cone, convex hull, mesh | the enclosing capsule along the longest axis |
| Compound | up to 4 capsules from the largest children |
| Character with a ragdoll or hit capsules (spec 93 § 2.3) | up to 8 limb capsules (feet, shins, thighs, hips, hands) instead of the body capsule, while within the T2 distance |

Each proxy carries the body's linear and angular velocity and its mass (characters: `CharacterBody::mass`, default
70 kg). `FoliageContact` (optional component) overrides: `Off`, `ProxyOnly(capsules)`, or a `strength` scale. A
static collider is never a pusher (it is shelter, § 5.3).

### 6.2 Contact detection

- **GPU**: proxies are binned into a camera-centred 2D grid of 2 m cells (a pusher spans its swept capsule over the
  tick, so a fast body leaves no gaps); each T1/T2 plant tests the proxies in its cells against its bounding cylinder,
  then its bone capsules (segment-to-segment distance).
- **CPU mirror**: the same tests on the CPU for plants within 30 m of a gameplay-relevant pusher (players, AI agents,
  vehicles), on the simulation tick, against the plant's cooked capsules in their *rest* pose plus the T0 envelope;
  this answers the gameplay signals (§ 6.5-6.7) deterministically, independent of the GPU's state.

### 6.3 Plant response (bushes, branches, trees)

1. **Modal contact force.** A contact of proxy `p` with bone capsule `b` at penetration `δ` along normal `n` applies
   `F = k_c δ n + c_c ((v_p − v_b) · n) n` at the contact point, projected into every mode through the bone's
   displacement shape (`f_k += d_k(b) · F`). `k_c` is chosen per bone so the contact settles within two ticks.
2. **Mass and speed.** Pushers are **driven** (characters, kinematic bodies, powered vehicles: they keep their path)
   or **passive** (dynamic bodies with no drive: a thrown crate, a ball). A driven pusher parts the plant as far as the
   geometry needs whatever its mass (the plant's reaction goes to resistance, § 6.5), and a faster passage leaves a
   larger ring-down. A passive pusher pays for the plant's elastic work out of its kinetic energy
   (`½ m v² ≥ Σ ½ θᵀ K θ` over the contact), so a light ball barely moves a sapling and is stopped by it, and a heavy
   one bends it and slows. The force cap `|F| ≤ m_p |v_p| / dt_eff` (`dt_eff = 0.25 s`) keeps one tick's impulse
   within the pusher's momentum in both cases. A pusher at rest holds its penetration (a character standing in a bush
   keeps it parted).
3. **T2 correction for large contact.** A promoted plant (T2) keeps a per-joint correction `δθ` as state while it is
   in contact. Each tick the correction first relaxes toward zero through the joint springs, then a compliant position
   solve (extended position-based dynamics in joint space with each joint's compliance `1/k`, 8 Gauss-Seidel
   iterations, ≤ 32 bones of the contacted subtree, contact points every 5 cm along each bone) restores
   non-penetration against the proxies with the modal pose as the target. A joint whose correction would pass
   `α_max` is clamped and the rest of the overlap is accepted (a stem rooted in a character's path bends as far as it
   can and the leg passes it), counted as `pass_through`. The modal contact force (item 1) alone leaves stems inside
   the pusher by most of its radius (prototype, § 15.3), so T2 is what lets a character walk *through* a bush.
4. **Release with the coupled dynamics.** When the contact ends, the held correction and its last rate are projected
   into the modal coordinates (`q_k += φ_kᵀ M δθ`, `q̇_k += φ_kᵀ M δθ̇`; exact for the kept modes since they are
   mass-normalized), and the out-of-basis rest decays through the bone's own spring at the first-mode frequency.
   (Projecting the correction into the modes every tick instead, while the contact lasts, lets the stiff modes pull
   the stems back into the pusher between solves: 11 cm of residual penetration in the prototype against about
   0.3 cm when it is held.) The
   branch therefore springs back, overshoots and rings down with the whole plant (R1), instead of snapping.
5. **Two-way force.** The plant's reaction (`−F`) is reported per pusher per tick (§ 6.5).

### 6.4 Grass parts and recovers

Grass blades have no state; trampling is a camera-centred 2D **trample field** (§ 7.2) that each pusher's proxy
footprint stamps every tick: the bend direction (away from the proxy's axis, blended with its velocity), the strength
(from the footprint depth: `clamp((m_p / 70 kg)^(1/3) · (0.5 + 0.5 min(|v_p| / 2 m/s, 1)), 0, 1)`), and the tick. The
blade's bend is evaluated analytically from the age of its texel: held for the grass class's hold time, then a
damped spring-back (the closed-form step response, § 4.5) with the class's recovery time. Defaults: lawn hold 0.5 s /
recovery 1.5 s; meadow 2 s / 8 s; tall grass 5 s / 30 s; **crushed** (pusher above 500 kg, or a class flag) 30 s /
120 s. A walking character leaves a parted wake that closes behind it; a vehicle leaves tracks that stay for
minutes. Trails outside the field's window are kept as a CPU list of swept segments (≤ 4096, oldest dropped) and are
re-stamped when the camera returns.

### 6.5 Resistance (two-way)

A CPU **vegetation density** grid (1 m cells near pushers; from the scatter density, placed plants' contact hulls and
the grass class) gives a resistance per cell. Characters: `FoliageResistance` scales the desired speed by `1 −
min(cap, r · density)` (default caps: tall grass 10 %, dense shrub 40 %; 0 for lawns), applied in `FixedUpdate`
before `move_character`, deterministically. Dynamic bodies: a drag force `−c_veg ρ_veg |v| v` from the same grid and
the reaction forces of § 6.3. Project setting `foliage.resistance` (default on for characters, off for bodies above
2000 kg so vehicles are not slowed by grass).

### 6.6 Rustle audio

The contact stage emits `FoliageRustle { position, intensity, class, entity }` events (one per plant per contact
start, then at most 4 Hz while the contact moves), with intensity from the relative speed and the plant's leaf area;
`regia_audio` plays them from the class's rustle bank (8 voices, nearest first). The ambience `Rustle` layer
(ADR-2442) reads the local canopy wind speed from the field's CPU mirror at the listener instead of the global
`SceneWind`, so a gust front is heard arriving through the trees.

### 6.7 Disturbance signal

`FoliageDisturbance { position, radius, intensity, source, team, tick }` is emitted from the CPU mirror (§ 6.2) for
gameplay-relevant pushers: intensity grows with speed and mass and with the plant's class (dry brush is loud, lawn is
silent); crouch-walking at under 1 m/s through tall grass stays under the default hearing threshold. `regia_ai`
perception receives it as a hearing stimulus (`HearingEvent`, `source = Foliage`) and as a visual stimulus (vegetation
moving inside the observer's view cone within its sight range). Deterministic: the same inputs give the same events on
every run and on the server.

### 6.8 Budgets and LOD for contacts

Pushers are ranked: players first, then other characters, then bodies, by distance to the camera. Per tier (§ 15): a
maximum pusher count (excess pushers still stamp grass and still emit CPU disturbance, but do not move T1 plants), a
maximum T2 plant count (excess contacts become T1 modal contact forces, then T0 impulse events), and a limb-capsule
distance. Every overflow is counted in `foliage.dynamics`.

### 6.9 Networked play

Pushers come from the transforms the simulation already replicates, evaluated on the simulation tick; the server is
authoritative for gameplay results (resistance, disturbance, breaks), which are computed on its CPU mirror and
replicated as events where a client needs them. Visual foliage on each client is driven by the same seeded wind, the
same gust events and the same pusher history, so two clients see the same plants move the same way within the
float tolerance of their GPUs (§ 13); a late joiner's trample field is rebuilt from the replicated trail list.

## 7. Grass at scale

### 7.1 Blades in the field

The terrain grass field (`regia_terrain::gpu::grass`, ADR-1400) keeps its blades and LODs; its motion source changes
from the global terrain wind to the field: each blade (a quadratic Bézier with length preservation, § 17) reads the
near volume at its patch (two samples: ground and tip height), its own phase-offset turbulence, and the trample
field. The blade's response to wind is the closed-form response of a single-mode blade (frequency by grass class,
2-5 Hz) to the sampled wind, plus the T0 event response to passing gust fronts, so a front visibly travels across a
meadow. `TerrainWind` stays the field's default when no `SceneWind` is set (spec 82). Counts per tier in § 15.

### 7.2 The trample field

A camera-centred clipmap (Desktop High 512² texels of 0.125 m = 64 m; § 15), one `u32` per texel: bend direction
(8 bits), strength (8 bits) and the stamp tick (16 bits, wrapping; an age past the class's total recovery reads as
no trample). The stamp pass writes with an atomic max, so the newest stamp wins. The field scrolls in whole texels;
the slab entering the window is re-stamped from the CPU trail list (§ 6.4).

## 8. Rendering

### 8.1 Motion bounds per cluster

The cook stores, per meshlet (cluster) and mode, the maximum displacement any of its vertices can take per unit modal
coordinate, `m_c,k = max_v |d_k(v)|` (with the rotation reconstruction's arc correction), grouped into at most 8
**cluster groups** per plant (clusters by bone depth). The bounds pass writes per moving instance and group the motion
radius `r_g = Σ_k |q_k| m_g,k + r_contact + r_flutter` for the current and previous tick. Culling grows a cluster's
sphere by its group's radius only (calm plants by nothing), replacing the per-instance worst case `sway_reach`
(spec 98 § 8d) for dynamic plants; `FoliageSway` plants keep `sway_reach`. A T0 plant's radius is the analytic bound
of its synthesized response plus its active events.

### 8.2 Shadow cache refresh only for moving pages

A plant enters the dynamic-caster class (spec 88 § 2.3) only while it actually moves in a refreshed cascade: per
instance, the bounds pass also keeps `drift = Σ_k |q_k − q_k^drawn| m_k` against the state its pages were last drawn
with; when the drift stays under half a shadow texel of that cascade the instance is static for the page cache and
its pages are kept. In calm air no page redraws; in a breeze only the pages under swaying crowns redraw; a contacted
bush dirties its own pages and no others. `DynamicCasterReport` gains `foliage_moving`, `foliage_still` and
`foliage_pages` (§ 12).

### 8.3 Exact motion vectors

The velocity pass reconstructs each vertex at the previous frame's interpolated state (the previous tick pair and
fraction are kept), so motion vectors are exact for T1 and T2; T0 evaluates its closed form at the previous frame's
time with the previous frame's field statistics; grass evaluates the trample field with the previous frame's tick and
the previous volume (the near volume keeps two time slices). This also fixes spec 88's known approximation (the
previous offset uses this frame's wind).

### 8.4 No popping

- **Tier changes** cross-fade over 0.5 s: a promoted plant's T1 state is initialized from its T0 closed form (position
  and velocity per mode, both analytic), so the switch is continuous to first order; a demoted plant's T1 decay is
  handed to T0 as an event (§ 4.5) and the remaining difference fades.
- **LOD changes** share one skeleton across a plant's LODs (the auto-rig binds every LOD to the same bones), so a LOD
  switch does not change the motion.
- **Distance**: motion never stops at an "animation distance"; T0 continues out to the far cards and impostors (spec
  88's adopters bake the cards, § 2.5), whose vertex stage leans each card by the first mode. The existing
  visibility-buffer sway fade (`SWAY_FADE_START`, `SWAY_FADE_END`) applies to `FoliageSway` only.

## 9. Authoring

### 9.1 Auto-rig of any static plant mesh

Input: a static mesh (any import) and a ground point (the lowest vertex cluster by default). Steps, all at cook time
and deterministic: (1) split into connected components; the largest component touching the ground point is the
**woody body**, small detached components are **leaf clusters**; (2) on the woody body, compute geodesic distance
from the root over the mesh graph and slice it into level sets of a fixed step (a Reeb-graph style skeleton); each
connected ring of a slice is a node, its centroid the joint and its mean radius the section radius; (3) link nodes
across slices into branches, splitting where a slice's ring count grows; (4) simplify to the bone budget (merge the
shortest collinear segments first, never below four segments per branch longer than 1 m); (5) attach each leaf
cluster to the nearest bone and bind every vertex to its nearest bone and that bone's parent; (6) if the mesh carries
plant-export `_WIND` attributes (layout 1), use their branch level and pivots as hints. Output: the skeleton and
binding in `.plantdyn.ron`, a report (bone count, unbound vertices, the leaf clusters found). Bars in § 14.
Built (ADR-10995): step (1) tells leaves from wood by shape (flat or open parts are leaf clusters) and joins a woody
part whose base lies inside a branch to that branch, because plant exports and most hand-built plants make every side
branch a separate tube; size alone would turn branches into leaves.

### 9.2 Presets

Grass clump, reed, fern, shrub, dense shrub, broadleaf sapling, broadleaf tree, conifer, palm, bamboo, dead tree,
crop; each sets wood density, bending modulus, damping ratio, leaf areal density, drag coefficient, reconfiguration
exponent, leaf width (flutter), resistance class, rustle bank, trample class, breakability and modulus of rupture.
A preset also checks the first-mode frequency against the field-measured band for its height (trees: roughly
proportional to trunk diameter over height squared, § 17) and the panel warns when a tuned plant leaves it.
Built (ADR-10995): the band is 0.25-3 × the uniform cantilever of the preset's wood, with `d` the main stem's diameter
a quarter of the way up it; `foliage.adopt` matches a sway by the static top deflection at 10 m/s.

### 9.3 Editor

A **Foliage Dynamics** panel: the rig view (bones over the mesh, editable joints, add/remove/merge bones, re-run
auto-rig), the preset and every per-bone-group override as live sliders (a change re-cooks the modal model in the
background, ≤ 50 ms target, and the viewport plant switches without a pop), a mode viewer (play each mode, its
frequency and damping), and a wind tester (a gust, a blast, a push capsule dragged with the mouse). **Group painting**:
a brush over scatter and placed plants that writes a preset or a stiffness and damping scale per instance group (a new
per-instance field, § 11.2). **Debug views**: mass, first-mode frequency, stress ratio (current bending stress over
the modulus of rupture), contact (pushers, capsules, contact points, T2 plants), tier, motion bounds, and wind (field
slices with arrows, gust fronts, sources, shelter).

### 9.4 Agent protocol

Every control above is an agent method (§ 12); the panel and the methods share one code path (Rule 8).

## 10. Weather coupling

### 10.1 Rain weight

Wet leaves carry a water film: `Δm = ρ_water · t_film · A_leaf · wetness` (film 0.1-0.3 mm by preset, wetness from spec
99's surface wetness). The added mass lowers each mode's frequency by `sqrt(M_k / (M_k + Δm_k))` (first-order
perturbation from the cooked leaf-mass participation of each mode, so no eigen solve runs at run time) and adds a
static droop (§ 10.2). Rain drops also add a small random forcing on leaves (flutter amplitude × rain rate).

### 10.2 Snow load

Snow accumulates on upward-facing leaf and branch area from spec 99's snow depth: a static load `f_k = d_k · g Δm`
gives the droop `q_k = f_k / ω_k²` plus the static residual (§ 3.3). When a bone's deflection or the stress ratio
passes the preset's shed threshold (or a gust shakes it), the snow on that bone's subtree is shed: a VFX burst at the
bone, the load resets, and the plant springs up through its modes.

### 10.3 Storm breaks

The bending stress at a bone is `σ = M / S`, with the moment `M = k |α_local|` from the reconstruction. When `σ`
exceeds the preset's modulus of rupture times a per-plant flaw factor (seeded 0.6-1.0) for a breakable plant, the
bone breaks: its subtree is hidden in the plant (bone scale 0) and spawned as a debris body through the destruction
system (`regia_physics::destruction`, ADR-1597; a convex proxy from the subtree's capsules, mass from the cook),
with the plant's current velocity. Breaks of plants flagged gameplay-relevant are decided on the CPU mirror on the
server (deterministic, replicated); purely visual breaks may be decided on the GPU and are not replicated.

### 10.4 Rustle from the same field

§ 6.6: one wind field drives plants, grass, ambience and contact rustle, so what is seen and heard agree.

## 11. Migration and compatibility

### 11.1 `FoliageSway` stays

`FoliageSway` (Classic and Natural), its adopters, the `Wind` material-graph node and the dynamic-caster class keep
working and keep their goldens. A mesh with a `.plantdyn` model and the `FoliageDynamics` component uses dynamics; a
mesh with only a swaying material sways as before. Both read the new field: `FoliageSway` reads the field's mean
through graph slot 0 `zw` (the field's value replaces the global wind only when the project turns on
`foliage.field_drives_sway`, default off), so old frames do not move. Slot 0 is per material, so the field is sampled
once per frame at the view (the mean at the 10 m reference height over the eye's column, with shelter; ADR-14802).
A mesh that has `FoliageDynamics` loses its sway stage (`FoliageSway::still`), so it never bends twice.

### 11.2 Formats (new families, batch 4)

- `.plantdyn.ron` v1 (source): the skeleton, the binding source (export, skin, auto-rig options), the preset and the
  overrides. Cooked `.plantdyn.bin` v1: modes, shapes, wind projections, static residuals, contact capsules, cluster
  group bounds, the vertex binding stream. Both new families: format-hashes rows, fuzz targets
  (`plantdyn-ron`, `plantdyn-bin`), corpus fixtures, `regia upgrade-project` support (version 1 only).
- `config/foliage.ron` v1: project tier overrides, trample classes, resistance and rustle settings.
- Per-instance dynamics group (§ 9.3 painting): a new optional sidecar `.scatterdyn.bin` v1 keyed by the painted
  instance's id; `.scatter.ron` v3 and `.scatterpaint.bin` v1 are unchanged (no frozen family is bumped).
- `WindSource`, `FoliageDynamics`, `FoliageContact` and `FoliageResistance` are reflected components saved in scenes by
  the existing reflection path (no scene format change).
- A migrator `regia foliage adopt <mesh>` (and `foliage.adopt` on the agent) converts a `FoliageSway` plant into a
  dynamics plant: it auto-rigs the mesh, picks the preset whose first mode matches the sway's `stiffness` and
  `height_m` best, and keeps the material (dropping its sway stage only when the dynamics model is written).

## 12. Agent-protocol surface

Reads: `foliage.dynamics` → `{ tier, budgets, counts: { t0, t1, t2, pushers, contacts, dropped_pushers,
dropped_contacts, dropped_ticks, pass_through }, gpu_ms: { measured, wind, pushers, modal, bones, trample, bounds }
(each pass time null while `measured` is false: unmeasured, never a zero cost), shadow: { foliage_moving,
foliage_still, foliage_pages } }`; `foliage.plant { entity | asset }` → rig, modes (`hz`, `zeta`), mass, preset,
instance state (`tier`, `q`, `drift`); `foliage.contacts` → current contacts (pusher, plant, bone, depth, force);
`foliage.trample { center, radius }` → samples; `foliage.disturbances { since_tick }`; `wind.field` → layers, gusts in
flight, sources, shelter at the camera; `wind.sample { points[], tick? }` (CPU mirror).
Edits: `foliage.set_dynamics { tier?, budgets? }`; `foliage.set_plant { asset, preset?, overrides? }` (re-cooks);
`foliage.auto_rig { mesh, root?, bone_budget? }` (heavy); `foliage.paint { stroke, preset | scales }`;
`foliage.adopt { mesh }`; `foliage.debug_view { view }` (`off`, `mass`, `frequency`, `stress`, `contact`, `tier`,
`bounds`, `wind`); `wind.set_field { turbulence?, gustiness?, seed? }`.
Play: `wind.gust { direction?, amplitude, extent? }`; `wind.add_source { kind, ... }` / `wind.remove_source { id }`;
`foliage.push { position, radius, velocity, mass, ticks }` (a synthetic pusher for tests); `foliage.clear_trample`;
`foliage.break { entity, bone }`.
Errors: `F0002` (bad parameters, names the field), `F0003` (no renderer or no field, hint says what to add),
`foliage_no_rig`, `foliage_rig_too_large`, `foliage_unknown_preset`, `foliage_not_a_plant`, `wind_source_limit`.
Guide page `book/agents/foliage-dynamics.md`; `book/agents/foliage-wind.md` points to it for the field.

## 13. Determinism

- The field is a pure function of the world seed, the weather state (including the gust event list), the source list
  and the simulation tick. The CPU mirror is bit-identical across runs and across machines of one platform build
  (same as `regia_physics`, ADR-870); cross-platform bit identity follows the physics feature
  `physics-cross-platform-determinism` (fixed evaluation order, no fused multiply-add in the mirror).
- Gameplay results (resistance, disturbance, gameplay breaks) come only from the CPU mirror on the simulation tick;
  the server is authoritative and replicates them.
- GPU states are deterministic per device (fixed dispatch order, no atomics in the modal pass; the trample atomic max
  is order-independent). Across GPUs they agree within the float tolerance of the same recurrence (*measured* GPU vs
  CPU mirror, § 15.3); the visual bar is a tip-position difference under 1 cm after 60 s of identical input.

## 14. Tests and acceptance

Unit (no GPU, `regia_asset_pipeline` and `regia_scene`):

| Bar | Check |
|---|---|
| Modal accuracy | a 16-bone uniform cantilever cooks its first three frequencies within 1 % of Euler-Bernoulli (`β_n L` = 1.875, 4.694, 7.855; prototype 0.25 %), an 8-bone one within 2 % |
| Coupling | a step load on a parent makes its child tips move with the parent; the child-tip trajectory over 5 s matches a full-basis reference (all `2B` modes) within 2 % RMS with 8 modes plus the static residual (prototype 1.2 %); the test prints the error without the residual (prototype 13.7 %) |
| Static residual | a uniform wind load's static tip deflection with 4 modes plus the residual is within 2 % of the full static solve (without the residual: report the error) |
| Stability | one simulated hour at 40 m/s with gusts and contacts: no NaN, energy bounded, `|α| ≤ α_max` |
| T0 reactivity | a gust front passing a T0 plant gives a peak within 25 % of the T1 peak for the same plant and front; an impulse event gives a visible ring-down (≥ 3 zero crossings above 5 % of peak) |
| Field | a gust front's arrival times at points 100 m apart match its travel speed within 2 %; CPU mirror equals itself bit for bit over two runs; mirror vs GPU volume at grid points within 1e-4 relative |
| Shelter | behind a 10 m wall: ≤ 0.5 of free stream at 3 `H`, ≥ 0.8 by 15 `H` |
| Auto-rig | on every spec 68 export in the test library: every export branch pivot within 5 cm of a bone joint, bone count within ±10 % of the export's branch segments; a corpus static shrub mesh gives one connected skeleton with every vertex bound; cook ≤ 50 ms for 256 bones (recorded, not asserted) |
| Ground wave | a radial wave of the world displacement field passing a T1 plant: the root follows the field to 1e-5 m; the response equals a full-basis base-excitation reference within 2 % RMS with 8 modes plus the residual; a T0 plant's peak is within 25 % of the T1 peak; a zero field changes nothing (bit-identical frames) |
| Weather | rain mass lowers each mode by the perturbation formula within 2 % of a re-cook; snow droop within 2 % of the static solve; a storm breaks the same bone at the same tick in two runs |

Integration (lavapipe; `crates/regia_render/tests/foliage_dynamics.rs`, `regia_framework/tests/foliage_contact.rs`):

| Bar | Check |
|---|---|
| Character brushes a bush (owner) | a 70 kg capsule (r 0.3 m) walks at 1.5 m/s past a 5-stem shrub whose roots are outside its path: after each tick's solve no contact point is more than 1 cm inside the capsule; after the capsule clears, every tip springs back with at least one overshoot (not a snap), and after its own last contact rings down no slower than the same plant released freely from its pose at the release (decay per half period, brushed ≤ free + 0.04: the contact adds no ringing), and that free ring-down has the preset's damping (effective `ζ` of the decay where it is linear, within 10 % of the preset's; ADR-11096 lead decision 2: the former "within 5 % of peak within 2 first-mode periods" number came from the prototype's fixed-tick reading, ADR-11139, and needs `ζ` ≥ 0.12, above the sourced leaf-on 0.064-0.108 of Jackson et al. 2019, § 17); a stem rooted in the path bends to `α_max` and is counted as `pass_through` |
| Response scales | driven pusher: peak tip deflection strictly increasing in passage speed (0.5, 1.5, 4 m/s; prototype 22.4, 24.6, 25.8 cm) and within 5 % across masses 5, 70, 2000 kg (geometry decides); passive body thrown at a sapling: deflection strictly increasing in mass (0.5, 2, 10, 70 kg) and speed, and the body's kinetic energy falls by the plant's elastic work within 10 % |
| Coupled spring-back | pushing one branch moves its parent and siblings (non-zero, phase-lagged), unlike an independent-spring model |
| Grass trail | behind the walking capsule blades bend > 45° in a strip of its width; three recovery times later < 10 % bend; a 30 m/s vehicle leaves a continuous track (no gap > 1 texel) |
| Automatic pushers | a dynamic ball, a kinematic platform and a character without any foliage component all part grass and move a bush; `FoliageContact::Off` does not |
| Budgets | with more pushers and contacts than the tier allows, the overflow counters match and the nearest/players-first rule holds |
| Feedback | resistance slows the character by the configured cap in dense shrub and not on lawn; one rustle event per contact start; disturbance events identical across two runs and on a replay |
| Bounds | over 10⁴ random states every displaced vertex lies inside its cluster's grown sphere, and the grown radius is never more than 2× the true maximum |
| Shadows | calm air: `foliage_pages` = 0; one contacted bush dirties only the pages its bounds cover; `drift` under half a texel keeps pages |
| Motion vectors | reprojecting the previous frame by the velocity buffer matches the previous frame's foliage pixels with mean error < 0.05 px |
| No popping | at a T0↔T1 switch and at a LOD switch, the maximum screen-space vertex jump is < 0.5 px at 1080p |
| Migration | every existing `FoliageSway`, grass and scatter golden and test is unchanged with the default settings |
| Agent | every method's defaults, ranges and error codes; `wind.sample` equals the mirror |

Per-tier bars (lead, real devices): § 15. By eye (owner): the forest sample with a storm front crossing it, a
character running through undergrowth, a helicopter landing in a meadow.

## 15. Performance budgets per tier

### 15.1 Capacity

| Tier (device) | T1 plants × modes | Bones rebuilt | T2 plants | Pushers | Grass blades | Trample window | Near wind volume | GPU ms (all foliage-dynamics passes) |
|---|---|---|---|---|---|---|---|---|
| Desktop High (RTX 5080, 1440p) | 65,536 × 16 | 1 M | 1,024 | 64 | 4 M | 512² × 0.125 m | 128×32×128 @ 2 m | ≤ 0.35; *measured* 0.601, p99 0.714 (known issue; modal + bones alone 0.410, § 15.3) |
| Desktop Low (GTX 1080 class) | 16,384 × 8 | 256 k | 256 | 32 | 1 M | 256² × 0.25 m | 64×16×64 @ 4 m | ≤ 0.40; not run: a test machine unreachable (the row on the 5080: 0.154) |
| macOS (M5) | 16,384 × 8 | 256 k | 256 | 32 | 1 M | 256² × 0.25 m | 64×16×64 @ 4 m | ≤ 0.40; *measured* 1.223, of which modal + bones 1.206 (known issue; the other passes' Metal intervals are suspect, § 15.3) |
| Steam Deck | 8,192 × 8 | 64 k | 128 | 16 | 512 k | 256² × 0.25 m | 64×16×64 @ 4 m | ≤ 0.50; *measured* 1.41 (known issue, § 15.3) |
| iOS (iPhone 17 Pro class) | 4,096 × 4 | 32 k | 64 | 8 | 256 k | 128² × 0.25 m | 32×8×32 @ 4 m | ≤ 0.50; not run: no signing identity (the row on the Mali-G715: 3.92) |
| Android Mali (Pixel 9 Pro) | 2,048 × 4 | 16 k | 32 | 8 | 128 k | 128² × 0.25 m | 32×8×32 @ 4 m | ≤ 0.60; *measured* 1.14 (known issue, § 15.3) |
| No compute (WebGL2-class) | T0 only | — | — | CPU events | field grass only | — | analytic | vertex cost only; not run: no WebGL2 device run |

The Deck, iOS and Android rows refresh the near volume every second tick (time-interpolated). T0 plants are
unlimited (no state); their cost is in the vertex stage, budgeted with the scatter field. CPU: the
mirror ≤ 0.3 ms per tick for 16 gameplay pushers on the Deck; pusher extraction ≤ 0.05 ms for 64 pushers.

### 15.2 Shadows

The dynamic-caster budget of spec 88 § 8 stays (≤ 0.5 ms extra shadow time on the 5080 when a quarter of cascade 0's
pages redraw); § 8.2 lowers the page count in calm and light air, which the maintainers record as `foliage_pages` next to
the old `dynamic_pages` on the forest sample.

### 15.3 Prototype measurements

`cargo run -p regia_render --example foliage_modal_cost -- --sweep` (the three passes of § 2 in isolation, median of
32 timestamped runs).

Memory layout (measured, and binding on the builders): modal state is stored **mode-major** (all plants' mode `k`
contiguous, so a wave's loads and stores are contiguous), and plants are dispatched **sorted by species** (a wave reads
one species' shape and transition tables). With plant-major state and species interleaved across neighbouring
threads, the Deck's modal step is 5.2× slower (65,536 × 16: 4.24 ms against 0.81 ms) and its bone rebuild 3.8× slower
(1 M bones × 16 modes: 11.4 ms against 3.0 ms); the 5080's 64 MB cache hides most of it (modal 0.051 against 0.015 ms).

RTX 5080 (the test machine, Vulkan, PCIe Gen5 x8; 2026-11-25; GPU timestamps, median of 32, `FOLIAGE_BATCH=16`):

| Pass | Configuration | GPU ms |
|---|---|---|
| Wind volume | 128×32×128 cells (524,288), 3 noise octaves, 4 gust bands, 8 sources | 0.030 |
| Wind volume | 64×16×64 | 0.006 |
| Modal step | 65,536 plants × 16 modes, 16 pushers | 0.015 |
| Modal step | 131,072 × 16 | 0.026 |
| Modal step | 524,288 × 16 | 0.185 |
| Modal step | 1,048,576 × 8 | 0.194 |
| Bone rebuild | 1,048,576 bones × 16 modes (65,536 plants × 16 bones) | 0.177 |
| Bone rebuild | 2,097,152 bones × 16 modes | 0.422 |
| Bone rebuild | 262,144 bones × 8 modes | 0.024 |
| Bone rebuild | 1,048,576 bones × 8 modes | 0.114 |

**1 M bones** rebuild in 0.18 ms and **1 M plants × 8 modes** integrate in 0.19 ms on the 5080. The Desktop High row
of § 15.1 (the 128×32×128 volume, 65,536 × 16, 1 M bones) is 0.030 + 0.015 + 0.177 = 0.22 ms before trample and
bounds, inside its 0.35 ms. Without `FOLIAGE_BATCH`, dispatches under about 1000 workgroups read about 0.001 ms on
this driver (a timestamp artifact, not a cost).

Steam Deck (LCD, RADV VANGOGH, SteamOS; same binary built on the build server; 2026-11-25; `FOLIAGE_BATCH=4`, median of 32;
the GPU clock governor was left as it was):

| Pass | Configuration | GPU ms |
|---|---|---|
| Wind volume | 128×32×128 | 0.96 |
| Wind volume | 64×16×64 (the Deck row) | 0.20 |
| Wind volume | 32×8×32 | 0.027 |
| Modal step | 8,192 × 8 (the Deck row), 16 pushers | 0.065 |
| Modal step | 65,536 × 16 | 0.78 |
| Modal step | 1,048,576 × 8 | 9.6 |
| Bone rebuild | 65,536 bones × 8 modes (8,192 plants × 8 bones) | 0.16 |
| Bone rebuild | 131,072 bones × 8 modes | 0.30-0.35 |
| Bone rebuild | 1,048,576 bones × 16 modes | 3.0 |

The Deck row of § 15.1 is therefore 0.10 (the volume refreshed every second tick) + 0.065 + 0.16 = 0.33 ms before
trample and bounds, inside 0.5 ms with the 64 k bone cap; 1 M bones (3.0 ms) are a desktop-only number.

Pixel 9 Pro (test device, Mali-G715, Vulkan, Android 16; binary built with `cargo ndk --platform 26`; 2026-11-25;
`FOLIAGE_BATCH=4`, median of 32):

| Pass | Configuration | GPU ms |
|---|---|---|
| Wind volume | 32×8×32 (the Android and iOS rows) | 0.071 |
| Wind volume | 64×16×64 | 0.60 |
| Modal step | 2,048 × 4 (the Android row) | 0.042 |
| Modal step | 4,096 × 4 (the iOS row, on Mali) | 0.073 |
| Bone rebuild | 16,384 bones × 4 modes (the Android row) | 0.072 |
| Bone rebuild | 32,768 bones × 4 modes | 0.16 |
| Modal step / bones | 65,536 × 16 / 1 M bones × 16 | 0.67 / 5.9 |

The Android row is 0.036 (the volume every second tick) + 0.042 + 0.072 = 0.15 ms before trample and bounds, inside
0.6 ms. The iOS row's counts cost 0.28 ms on this Mali. An iPhone measurement is owed (signing).

CPU mirror agreement (`--verify`): 4096 plants × 8 modes after 240 ticks under a constant wind: lavapipe equals the
CPU `f32` recurrence bit for bit; the 5080 and the Deck differ by at most 1.4e-6 on a peak of 5.35 (2.7e-7 relative),
the Mali-G715 by 3.8e-6 (7.1e-7 relative).

**Acceptance runs** (work item v09-foliage-acceptance, ADR-11211; 2026-11-27). These are the production passes at each tier's
full § 15.1 row: `cargo run -p regia_terrain --example foliage_dynamics_bench -- <tier>`. The columns are GPU ms per
frame of one simulation tick, the median of 32, with each dispatch repeated `FOLIAGE_BATCH` times and divided.
"Wind" is the near volume per tick; for the Deck and the mobile rows, half a refresh. "Coarse" is the 128×8×128 level
at 1/15. "Bounds" is 8 cluster groups per T1 plant. "Trample" is the prepare pass every frame plus one stamp per
pusher. The plants are 8 species of a binary branching skeleton (depth 3 at 8 bones, 4 at 16). T2 contact runs on the
CPU in this build and is not in the total. The grass blades are a vertex-stage cost (`grass_cost`).

| Device (tier row) | Wind | Coarse | Modal | Bones | Bounds | Trample | Total | Bar | Result |
|---|---|---|---|---|---|---|---|---|---|
| RTX 5080, Vulkan, Gen5 x8 (Desktop High) | 0.072 | 0.002 | 0.146 | 0.264 | 0.109 | 0.009 | **0.601** (p99 0.714) | 0.35 | miss: known issue (modal + bones alone 0.410); 2026-12-10, median of 600 |
| RTX 5080 (Desktop Low / macOS row) | 0.021 | 0.002 | 0.025 | 0.026 | 0.027 | 0.004 | 0.104 (p99 0.106) | 0.40 | met on the 5080; not the row's device; 2026-12-10 |
| RTX 5080 (Deck row) | 0.010 | 0.002 | 0.008 | 0.009 | 0.010 | 0.004 | 0.043 (p99 0.045) | 0.50 | met on the 5080; not the row's device; 2026-12-10 |
| Steam Deck, RADV VANGOGH (Deck) | 0.217 | 0.040 | 0.428 | 0.535 | 0.163 | 0.029 | **1.412** | 0.50 | miss: known issue |
| Steam Deck (Desktop Low row, for scale) | 0.433 | 0.040 | 1.078 | 2.364 | 1.429† | 0.030 | 5.373† | 0.40 | not the Deck's row |
| Pixel 9 Pro, Mali-G715, Vulkan (Android) | 0.149 | 0.094 | 0.177 | 0.557 | 0.099 | 0.062 | **1.139** | 0.60 | miss: known issue (before the bone pass fix: 3.713, bones 3.122) |
| Pixel 9 Pro (iOS row on the Mali) | 0.180 | 0.085 | 0.632 | 2.680 | 0.273 | 0.067 | 3.916 | 0.50 | for scale; not the row's device |
| GTX 1080 class (Desktop Low) | | | | | | | | 0.40 | not run: the a test machine (<lan-host>) had no route on 2026-11-27 and 2026-11-28 |
| Apple M5, Metal (macOS) | 0.008* | 0.001* | 0.316 | 0.890 | 0.008* | 0.000* | **1.223** | 0.40 | miss: known issue; modal + bones alone are 1.206. 2026-11-29 run with separate marker command buffers (ADR-11316): every interval is valid, but the starred ones do not scale with work and are not trusted |
| Apple M5 (Deck / iOS / Android rows, for scale) | | | 0.094 / 0.023 / 0.018 | 0.180 / 0.065 / 0.032 | | | 0.294 / 0.106 / 0.065 | | not the rows' devices; modal + bones 0.274 / 0.088 / 0.049; the totals include the untrusted marker-timed passes; 2026-11-29 run |
| iPhone 17 Pro class (iOS) | | | | | | | | 0.50 | not run: signing (the owner's new signing identity does not exist yet) |

† Recorded 2026-11-27 before the bounds harness fix on 16-bone tiers (`foliage_dynamics_bench.rs`): the pre-fix filter duplicated bones 1–7 into two cluster groups (23 bone-slots per plant instead of 16). The 5080 rows were re-timed on 2026-12-10 after the fix (`FOLIAGE_REPS=600`, all tiers, p99 from the `*_p99_ms` fields; the iOS and Android rows on the 5080 total 0.027 and 0.023 ms). Desktop High still misses without bounds (modal 0.146 + bones 0.264 = 0.410 > 0.35). The 8-bone tiers (Deck, iOS, Android) were unaffected.

The worst-case skeleton, one stem per plant (`FOLIAGE_TOPOLOGY=chain`, depth `B − 1`), costs: on the 5080, Desktop
High 1.462 ms (bones 1.113), Desktop Low 0.311, Deck row 0.079; on the Deck, the Deck row 1.792 (bones 1.020); on the
M5, the macOS row 2.560 (bones 2.263, modal 0.279; 2026-11-29 run).
On the Mali-G715 the chain Android row is 3.758 ms (bones 2.876; 4.513 before the fix). Mali numbers moved by up to 2× between back-to-back runs (the GPU clock governor was left as it was).

Found and fixed by this change (ADR-11211). The bone pass gave each plant one 64-wide workgroup, so only 8 to 16 lanes
did work. Before the fix: 3.305 ms for the Desktop High row's 1 M bones (chain) on the 5080, and 3.122 ms for the
Android row's 16 k bones (tree) on the Mali-G715. It now dispatches one thread per (plant, bone slot). The numerics
are unchanged.

Known issues (follow-up briefs; the numbers are the bars' gaps):

- **Desktop High misses 0.35 ms (0.601 ms median, 0.714 ms p99 on the 5080, 2026-12-10; modal + bones alone 0.410).**
  The modal step is 0.146 ms, about 10× the prototype's 0.015 ms at 65,536 × 16. The bone pass is 0.264 ms against the
  prototype's 0.177 ms, because it recomputes every ancestor's modal sum per bone (`O(depth × K)`; a two-phase pass
  removes the depth factor). The partitioned bounds pass is 0.109 ms (2026-11-27 total before the partition fix: 0.745
  ms†).
- **The Deck misses 0.50 ms (1.412 ms).** The modal step is 0.428 ms (prototype 0.065), the bone pass 0.535 ms
  (prototype 0.16), and the wind refresh 0.434 ms (prototype 0.20), counted at half per tick.
- **macOS misses 0.40 ms (1.223 ms on the M5; modal and bones alone 1.206).** The bone pass is 0.890 ms for 256 k
  bones, and the modal step is 0.316 ms. These two come from timestamps inside the production pass and scale with
  work (the Desktop High row on the M5: modal 2.308, bones 4.366). The 2026-11-29 run with separate marker command
  buffers (ADR-11316) gives valid, nonzero intervals for wind, coarse, bounds and trample, but they do not scale with
  work: wind is 0.0097 ms for the 128×32×128 volume and 0.0078 ms for the 64×16×64 one (8× the cells), 9× under the
  5080's 0.068 for the same volume; bounds is 0.0145 ms for the Deck row's 65 k slots and 0.0079 ms for the macOS
  row's 131 k; trample stays 0.0004 ms from 128² to 512². The starred cells are therefore not trusted (the markers
  likely do not bracket the work on this tile-based GPU). The miss does not depend on them. A trusted M5 split
  needs per-pass timestamps inside each production pass, as modal/bones already have.
- **Android misses 0.60 ms (1.139 ms on the Mali-G715).** The bone pass is 0.557 ms for 16 k bones (prototype
  0.072). The other passes total 0.582 ms, and of that the coarse level (1/15 of a 128×8×128 refresh per tick) is
  0.094: a per-tier coarse size is a cheap follow-up.
- The production wind volume costs about 2× the prototype's (5080 Desktop High: 0.068 ms against 0.030; Deck
  64×16×64: 0.434 against 0.20). It has more layers (shelter, canopy, roughness maps).
- On the 5080, dispatches under about 1000 workgroups still read near zero even with `FOLIAGE_BATCH=16` (iOS and
  Android rows, modal 0.0003 ms). Those cells are timestamp artifacts, not costs.

Cook-side and contact numbers (numpy prototypes of the spec lane, scratch only):

| Check | Result |
|---|---|
| 16-bone cantilever, first three frequencies vs Euler-Bernoulli | naive `k = EI/L`: −5.8 %, −5.2 %, −4.4 %; series-compliance rule: −0.10 %, −0.09 %, +0.25 % |
| 8-bone cantilever, same | rule: −0.41 %, −0.34 %, +1.30 % |
| 20-bone tree, child-tip response to a trunk step, RMS vs full basis | 4 modes 18.7 % (2.9 % with residual); 8 modes 13.7 % (1.2 %); 16 modes 0.34 % (0.03 %) |
| T0 closed form vs T1 ZOH, first mode under a gust front | 1.4 % of peak |
| Capsule (r 0.3 m, 1.5 m/s) past a 5-stem shrub: residual penetration | modal penalty 11.3 cm; T2 projected every tick 10.8 cm; T2 held (§ 6.3) about 0.3 cm after the solve |
| Same, spring-back after the capsule clears | not a bar: read at a fixed tick 0.53 s after the last contact over the largest tip; from the last contact, per tip, 4.18 first-mode periods (ADR-11139); the bar is the free-plant comparison of § 14 (ADR-11096) |
| Same, peak tip vs passage speed 0.5 / 1.5 / 4 m/s | 22.4 / 24.6 / 25.8 cm; unchanged across 5-2000 kg (driven) |


## 16. Platforms

All passes are WGSL compute with storage buffers and one `rgba16float` storage texture (or a storage buffer where
the backend lacks the storage format); no subgroup operations, no 64-bit atomics, no feature beyond what wgpu's
downlevel compute guarantees (Vulkan, Metal, DX12, and GLES 3.1 on Android). Workgroup size 64 (Mali and Apple prefer
it). A backend without compute (WebGL2-class) runs T0 and the field grass only (§ 15.1), which still move and still
react to gust fronts and impulse events. Android: the passes run in the same frame graph as today's compute passes;
the surface loss on pause (AGENTS.md § 5) does not touch them (states live on the device). macOS: compiled and
measured on the Mac (Rule 10).

## 17. Provenance

Public sources only; the formulations above and all code are Regia's own.

- Modal dynamics for animation: A. Pentland, J. Williams, "Good Vibrations: Modal Dynamics for Graphics and
  Animation", SIGGRAPH 1989; D. L. James, D. K. Pai, "DyRT: Dynamic Response Textures for Real Time Deformation
  Simulation with Graphics Hardware", SIGGRAPH 2002.
- Trees as coupled modal systems and the wind projection: R. Habel, A. Kusternig, M. Wimmer, "Physically Guided
  Animation of Trees", Computer Graphics Forum 28(2), Eurographics 2009; J. Diener, M. Rodriguez, L. Baboud,
  L. Reveret, "Wind Projection Basis for Real-Time Animation of Trees", Computer Graphics Forum 28(2), Eurographics
  2009; Y. Zhao, J. Barbič, "Interactive Authoring of Simulation-Ready Plants", ACM TOG 32(4), SIGGRAPH 2013.
- Stochastic response to turbulence (T0): M. Shinya, A. Fournier, "Stochastic Motion — Motion Under the Influence of
  Wind", Eurographics 1992; J. Stam, "Stochastic Dynamics: Simulating the Effects of Turbulence on Flexible
  Structures", Computer Graphics Forum 16(3), Eurographics 1997.
- Exact discretization of a damped oscillator under zero-order hold, step and impulse responses, mode-acceleration
  static correction: R. R. Craig, A. J. Kurdila, *Fundamentals of Structural Dynamics*, 2nd ed., Wiley 2006.
- Symmetric eigenproblem: G. H. Golub, C. F. Van Loan, *Matrix Computations*, 4th ed., 2013 (§ 8).
- Beam bending and the cantilever frequencies: S. Timoshenko, *Vibration Problems in Engineering* (Euler-Bernoulli
  cantilever, `β_n L` = 1.875, 4.694, 7.855).
- Tree sway frequencies and damping: R. Moore, D. A. Maguire, "Natural sway frequencies and damping ratios of trees:
  concepts, review and synthesis of previous studies", Trees 18 (2004).
  Leaf-on and leaf-off damping of whole broadleaf trees by pull-and-release: T. D. Jackson et al., "An architectural
  understanding of natural sway frequencies in trees", J. R. Soc. Interface 16(155):20190116 (2019).
- Drag reconfiguration of leaves: S. Vogel, "Drag and reconfiguration of broad leaves in high winds", Journal of
  Experimental Botany 40 (1989).
- Vortex shedding (Strouhal number about 0.2): R. D. Blevins, *Flow-Induced Vibration*, 2nd ed., 1990.
- Turbulence: G. I. Taylor, "The spectrum of turbulence", Proc. R. Soc. A 164 (1938) (frozen turbulence); J. C.
  Kaimal, J. C. Wyngaard, Y. Izumi, O. R. Coté, "Spectral characteristics of surface-layer turbulence", QJRMS 98
  (1972); J. Mann, "Wind field simulation", Probabilistic Engineering Mechanics 13(4) (1998); R. Bridson, J. Houriham,
  M. Nordenstam, "Curl-noise for procedural fluid flow", SIGGRAPH 2007.
- Canopy flow: M. R. Raupach, A. S. Thom, "Turbulence in and above plant canopies", Annual Review of Fluid Mechanics
  13 (1981). Windbreaks: G. M. Heisler, D. R. DeWalle, "Effects of windbreak structure on wind flow", Agriculture,
  Ecosystems and Environment 22-23 (1988). Hills: P. S. Jackson, J. C. R. Hunt, "Turbulent wind flow over a low
  hill", QJRMS 101 (1975).
- Blast: G. F. Kinney, K. J. Graham, *Explosive Shocks in Air*, 2nd ed., Springer 1985 (Friedlander waveform, scaled
  distance). Rotor downwash: J. G. Leishman, *Principles of Helicopter Aerodynamics*, 2nd ed., Cambridge 2006
  (momentum theory).
- Grass blades with recovery and collisions: K. Jahrmann, M. Wimmer, "Responsive Real-Time Grass Rendering for
  General 3D Scenes", I3D 2017.
- Base excitation by modal participation factors: A. K. Chopra, *Dynamics of Structures*, 4th ed., Prentice Hall 2012
  (earthquake response of multi-degree-of-freedom systems).
- Contact correction: M. Macklin, M. Müller, N. Chentanez, "XPBD: Position-Based Simulation of Compliant Constrained
  Dynamics", Motion in Games 2016.
- Skeletons from meshes: F. Lazarus, A. Verroust, "Level Set Diagrams of Polyhedral Objects", ACM Solid Modeling
  1999; O. K.-C. Au, C.-L. Tai, H.-K. Chu, D. Cohen-Or, T.-Y. Lee, "Skeleton Extraction by Mesh Contraction",
  SIGGRAPH 2008.
- Stress in trees under wind: S. Pirk, T. Niese, T. Hädrich, B. Benes, O. Deussen, "Windy Trees: Computing Stress
  Response for Developmental Tree Models", ACM TOG 33(6), SIGGRAPH Asia 2014.

## 18. Out of scope

Torsion modes; leaf-level rigid bodies; two-way coupling of the wind field with plants (plants do not slow the field
except through the static canopy profile); fluid simulation of the field (it is procedural plus sources);
plants as physics colliders for projectiles (cover uses the existing scenery colliders, ADR-8029); fire spread;
seasonal growth; a per-vertex flexible-body solver; the GPU-only decision of gameplay breaks.

## 19. Build order

Briefs `v09-foliage-*` (lead's queue, RELEASE AFTER v0.8.0; about 70 hours), in dependency order:

1. `v09-foliage-modal-cook` — skeleton import, per-bone properties, the eigen solve, cluster-group bounds,
   `.plantdyn` formats (§ 3, § 8.1, § 11.2).
2. `v09-foliage-wind-field` — layers, gust fronts, sources, CPU mirror, near volume (§ 5). Parallel with 1.
3. `v09-foliage-modal-runtime` — T1 integration, bone pass, vertex and visbuffer stages, T0, `config/foliage.ron`
   (§ 4). After 1 and 2.
4. `v09-foliage-contact` — **owner priority**: pushers from colliders, contact, T2, release (§ 6.1-6.3, § 6.8).
   After 3, in the first free slot.
5. `v09-foliage-contact-feedback` — resistance, rustle, disturbance, networked play (§ 6.5-6.7, § 6.9). After 4.
6. `v09-foliage-grass-trample` — the trample field and the grass in the field (§ 6.4, § 7). After 2 and 4.
7. `v09-foliage-render-bounds` — cluster bounds, shadow drift, motion vectors, cross-fades (§ 8). After 3.
8. `v09-foliage-auto-rig` — auto-rig, presets, the adopt migrator (§ 9.1-9.2, § 11). After 1.
9. `v09-foliage-editor-agent` — panel, painting, debug views, agent methods, guide page (§ 9.3, § 12). After 3 and 8.
10. `v09-foliage-weather` — shelter, rain, snow, breaks, ambience (§ 5.3, § 10). After 2 and 3.
11. `v09-foliage-acceptance` — the per-tier device runs and the owner's by-eye scenes (§ 14, § 15). After 5, 6, 7, 9
    and 10.
