# Spec 146: Crowd agents at runtime

Status: proposed (ADR-15606, ADR-15611). Version target: v0.9.6 ("Overflow", before `v1.0.0-alpha.1`).
Extends [Spec 85: Retargeting on real content, and crowds](85-retarget-crowds.md) (whose § 9 parked rows for GPU
animation, crowd-specific rendering, and a crowd editor panel are lifted by ADR-15606 and link here). Format
definitions live in [docs/formats/crowds.md](../formats/crowds.md) (additive format batch 4, frozen Sun 2027-01-10,
per ADR-10625).

## 1. Purpose, scope, and reuse of existing systems

Games need large numbers of active characters — crew, troops, spectators, and ambient pedestrians — behaving,
perceiving, moving, and rendering at 60 fps without duplicating the systems Regia Engine already ships.

This specification covers **only the runtime and authoring gaps** identified in ADR-15606. Every build change MUST
reuse the existing Regia systems listed below rather than re-implementing them.

### 1.1 Overlap and reuse matrix

| Existing Regia system | Crate / module | What it already provides | How v0.9.6 reuses it |
|---|---|---|---|
| Crowd animation | `regia_animation::crowd` (Spec 85 § 3) | `CrowdArchetype`, `CrowdAnimator`, phase-synchronized gait blending, stride matching, distance LOD intervals, bucketed pose sharing, exact-tier two-bone `lock_feet`, `CrowdAnimationPlugin` | Motion tree (§ 5) extends `CrowdArchetype` and `CrowdAnimator` in place, keeping pose sharing, stride matching, and exact-tier foot locking intact; archetypes without a motion tree behave identically to Spec 85 § 3 |
| Pose blending & sync markers | `regia_animation::{pose, sync, foot_ik}` | `Pose::blend_from`, `Pose::delta_from`, `Pose::additive_from`, `Pose::masked_blend_from`, `SyncMarker` phase sync concepts, `FootIkSettings::max_pelvis_drop`, `PlantLock` | Motion tree (§ 5) uses `Pose` operations for action cross-fades and additive layers, `SyncMarker`-compatible marker sync on transitions, and pelvis-drop clamping semantics on slopes |
| Crowd promotion | `regia_framework::crowd_promotion` (ADR-10992) | `CrowdPromotion`, `CrowdPromotionHooks`, `CrowdAgentLink`, `CrowdPromoted`, `CrowdHandoff`, `CrowdPoseHandoff`, `CrowdGaitTable`, capsule split (`CrowdCharacterBody`), `crowd_lod` debug view, server-owned net replication | Integration (§ 9.3) keeps `CrowdHandoff` wire-compatible and adds opt-in `CrowdBrainHandoff` / `CrowdMotionHandoff` components so promoted gameplay agents carry their brain variables and action state into `Blackboard` and `Animator`, and restore them on demotion |
| Navmesh crowd & ORCA | `regia_nav::{crowd, orca}` | `NavCrowd` (corridor steering, adaptive velocity sampling, off-mesh links, streaming dormancy, stuck ladder, formations), `orca_velocity_with_scratch` (2D XZ ORCA LP2/LP3) | Steering backend 1 (§ 9.2): brain outputs feed `NavCrowd` targets/speeds directly; ORCA solver is reused directly for local avoidance in flow-field and open-ground crowd steering |
| Deterministic grid crowds & flow fields | `regia_nav_det::{flow, crowd, grid}` | `FlowField`, `ClusterFlow`, `FlowCache`, `NavGrid::los` (integer DDA grid line of sight), `regia_nav_det::crowd::Crowd` choke lanes and slot bending | Steering backend 2 (§ 9.2): scales to 10,000+ agents in O(N) via `FlowField::direction_at` / `ClusterFlow`; batched perception (§ 4.3) uses `NavGrid::los` for zero-physics deterministic occlusion when `NavGrid` is present |
| Per-entity AI & perception | `regia_ai::{perception, perception_system, perception_hysteresis, utility, tick_budget, formation, formation_asset, squad, smart_object, state_tree, logic, goap}` | `Perception`, `Perceivable`, `HearingEvent`, `Attitudes`, `in_sight_cone`, `sight_holds`, `Blackboard`, `FormationFile` (`.formation.ron`), `FormationShape`, `AiSquad`, `SmartObjectIndex`, `AiTickBudget`, BT / StateTree / Utility / GOAP / LogicGraph | Hero and promoted characters keep BT/StateTree/Utility/GOAP unchanged; crowd perception (§ 4) reuses `in_sight_cone`, `sight_holds`, `Attitudes`, `HearingEvent`, and indexes ECS `Perceivable` entities alongside crowd agents; placement (§ 6) reuses `.formation.ron` and `FormationShape`; crew locators optionally bind to `SmartObjectSlot`s |
| Skinned instancing & compute skinning | `regia_render::{skin, skin_compute, frame/skinned_instancing}` | Row-packed `JointMatrix` (`Mat3x4`, 48 B), GPU-driven indirect skinned instancing (`set_skinned_instancing`, ADR-1368), per-instance `joint_base` into packed palette storage buffer, compute skinning twin path | GPU crowd animation (§ 7) evaluates clip textures in compute and writes `JointMatrix` palettes directly into the shared frame palette buffer so mid/far mesh tiers draw through existing GPU-driven skinned instancing (1 indirect draw per archetype × LOD × material) |
| Octahedral impostors | `regia_terrain::scatter::impostor`, `regia_terrain/src/gpu/{impostor, impostor_cull, impostor_common}.wgsl` | Hemi-octahedral parameterization (`hemi_oct_encode`/`decode`, Cigolle et al. 2014), 2×2 supersampled deterministic CPU rasterizer, edge dilation, alpha-preserving mipmaps (Castaño 2010), 3-tap barycentric parallax card shader and GPU cull | Animated crowd impostors (§ 8) extend the same hemi-octahedral encoding, deterministic CPU capture pipeline, and 3-tap parallax card shader to multi-frame `(clip, phase)` atlases with temporal blending, team tint masks, and mesh cross-fade |
| World HLOD & streaming | `regia_world::hlod`, `regia_scene::{streaming, spline}` | `Spline` (`regia_scene::spline::Spline`), `StreamGrid`, `FloatingOrigin` (`OriginShifted`), HLOD distance handoff | Path/spline placement (§ 6.2) reads `regia_scene::spline::Spline`; crowd coordinates react to `OriginShifted` like `NavCrowd` |
| Procgen nodes | `regia_procgen::nodes::{spawn, points, spline}` | `spawn.mesh`, `spawn.prefab` (`parse_pick`, `Weighted`/`ByAttr`/`GroupThenWeighted`, `POINTS` pin, `target_layer`), `PolygonData`, spline sampling, seeded `DetRng`/SplitMix64 | Placement (§ 6.5) adds `spawn.crowd` reusing `parse_pick`, `POINTS` input, `density > 0` filtering, and `target_layer`; area generator reuses `PolygonData` |
| Cloth simulation | `regia_physics::cloth` + ADR-15602 learned GPU cloth | Deterministic CPU XPBD cloth (Spec 55), learned GPU cloth + fallback chain (ADR-15602) | Clothed crowd agents (§ 9.1) plug straight into the ADR-15602 fallback chain (learned GPU cloth → XPBD LOD → skinned clothing → baked impostor) with zero duplicate cloth solver |
| Deterministic math & lockstep | `regia_core::math::det_*`, `regia_detsim::{math, float, rng, hash}` | Pure-Rust `det_sin`, `det_cos`, `det_atan2`, `det_exp`, `det_powf`, `det_yaw_quat`, `det_nlerp`, `det_min`/`det_max`/`det_clamp`, `DetRng` | Gameplay-tier crowd simulation (§ 2, § 3, § 4, § 5, § 6) uses only deterministic math and canonical float hashing |

### 1.2 Explicit non-goals

- Replacing behavior trees, state trees, utility AI, GOAP, or logic graphs for hero or promoted characters.
- Per-vertex animation textures (VATs) storing dense mesh vertex positions per frame; GPU crowd animation uses
  compact **bone-matrix (`Mat3x4`) clip textures** (§ 7, ADR-15611).
- Re-implementing cloth simulation for crowds; all crowd cloth delegates to ADR-15602 and Spec 55.
- Full-body IK retargeting, finger curl mapping, or retargeting additive clips (those remain parked in Spec 85 § 9).
- Visual authoring tools inside external companion apps (tracked separately as Tincal v0.7+ per ADR-15606 point 5).

---

## 2. Determinism contract (ADR-15606 point 2, ADR-15611)

Every crowd agent has an explicit simulation tier assigned at spawn:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CrowdAgentTier {
    /// Authoritative gameplay agent (troops, crew, anything gameplay reads).
    Gameplay,
    /// Scenery agent (background people, stands, distant traffic).
    Ambient,
}
```

### 2.1 Partitioned agent ID space

To prevent local ambient thinning or culling on a weaker machine from shifting gameplay agent indices, the runtime
partitions agent IDs (`CrowdAgentId(u32)`):

- **Gameplay IDs**: `0 .. MAX_GAMEPLAY_CROWD_AGENTS` (contiguous from 0; bit 31 = `0`, maximum `0x7FFF_FFFF`,
  practical default cap `65_536`).
- **Ambient IDs**: bit 31 = `1` (`AMBIENT_ID_BIT: u32 = 0x8000_0000`, lower 31 bits = deterministic placement index
  `0 .. N_ambient`).

Helper predicates `id.is_gameplay()` and `id.is_ambient()` are O(1) bit checks. Spawning, culling, or skipping an
ambient agent NEVER alters any gameplay agent's ID, slot index, iteration order, or digest.

### 2.2 Gameplay tier contract (IN the state hash)

1. **Execution domain**: CPU only, inside `FixedUpdate` at the fixed step (`FixedTime` / `CrowdSettings::fixed_step`).
   No GPU readbacks, no wall-clock timers, no frame `dt`.
2. **Math and containers**: Every transcendental uses `regia_core::math::det_*` (or `regia_detsim::math`). Float
   clamping/min/max on tie-sensitive paths uses `det_min`/`det_max`/`det_clamp` (or IEEE total order `f32::total_cmp`
   with NaN rejected to 0.0). No `HashMap`/`HashSet` iteration order may affect any state or reduction; parallel stages
   (`regia_core::tasks::par_chunks_mut`) read immutable snapshots from the start of the sub-stage and write strictly
   disjoint per-agent slots indexed by ascending `CrowdAgentId`.
3. **Hashed state (`CrowdSimDigest`)**: A dedicated FNV-1a 64-bit digest (`u64`, offset basis `0xcbf29ce484222325`,
   prime `0x00000100000001b3`) computed in ascending gameplay `CrowdAgentId` order over:
   - **Canonical float encoding**: `canonical_f32_bits(v)`: `-0.0` normalizes to `+0.0` (`0x0000_0000`); any non-finite
     value is clamped/sanitized to `0.0` before storage and counted in `CrowdSimStats::non_finite_sanitized`.
   - **Brain state**: `brain_id: u32`, `vars[0..16]` (canonical `f32` bits), `last_action_id: u16`, `action_hold_steps: u32`,
     `desired_speed`, `desired_heading_delta`, `steering_goal_mode: u8`, `steering_goal_pos[0..3]`,
     `additive_weights[0..4]`, `rng_state: u64`.
   - **Perception results**: `neighbor_count: u16`, `ally_density`, `crowd_density`, `nearest_neighbor_dist`,
     `sight_target_id: u32` (`u32::MAX` if none), `sight_bearing`, `sight_distance`, `sight_confidence`,
     `sight_memory_steps: u16`, `sound_intensity`, `sound_bearing`, `sound_distance`, plus the global
     `occlusion_cursor: u32`.
   - **Motion-tree state**: `current_action: u16`, `prev_action: u16`, `blend_t`, `blend_duration`, `action_phase`,
     `prev_phase`, `gait: u16`, `gait_weight`, `playback_rate`, `slope_pitch`, `slope_roll`, `pelvis_drop`,
     `active_additives: [(u16, f32, f32); 4]` (`layer_id`, `weight`, `phase`).
   - **Kinematics & steering**: `position[0..3]`, `velocity[0..3]`, `yaw`, `steering_state: u8`, `suspended: u8`.
4. **Invariance guarantee**: `CrowdSimDigest` MUST be bit-identical across:
   - Repeated runs with identical inputs and seeds;
   - Thread counts `1`, `2`, `4`, `8`;
   - Parallel chunk sizes `0` (serial), `1`, `16`, `64`, `256`;
   - SIMD / auto-vectorization settings (default release build vs scalar `glam` / `-C target-feature=-avx2` or
     `--features physics-cross-platform-determinism`);
   - Viewer camera positions (moving the camera changes presentation LOD tiers and culling, NEVER `CrowdSimDigest`);
   - Ambient agent count / budget (enabling, disabling, or capping ambient agents NEVER changes `CrowdSimDigest`);
   - Checkpoint serialize → restore → continue (rollback equivalence).
5. **Backward compatibility**: `CrowdAnimator::digest()` (Spec 85 § 5) remains unchanged for existing tests that
   verify pose-sharing palette determinism under a fixed viewer. Gameplay networking and rollback use `CrowdSimDigest`.

### 2.3 Ambient tier contract (OUTSIDE the state hash)

1. **Zero hash participation**: Ambient agents are NEVER fed into `CrowdSimDigest`, `PhysicsWorld::state_digest`,
   `regia_detsim::hash::DesyncHash`, match saves, rollback snapshots, or per-agent network replication.
2. **Shared initial spawn**: Every client spawns ambient crowds from the same `(placement_asset_id, placement_seed)`
   (§ 6), so all clients agree on where ambient agents begin at `t = 0`.
3. **Local divergence permitted**: After spawn, ambient agents may be stepped at reduced local cadence, simulated on
   GPU compute (for simple patrol/spline/flow ambient loops), culled outside the frustum, or thinned to fit the local
   machine's `CrowdBudget` (§ 8.4). Clients are explicitly allowed to disagree on ambient state after `t = 0`.
4. **Gameplay isolation**: Gameplay systems MUST NOT read ambient agent state. API enforcement:
   - `CrowdWorld::gameplay_agent(id)` and `CrowdWorld::iter_gameplay()` expose ONLY `CrowdAgentTier::Gameplay` agents;
   - `CrowdPerception` ignores ambient agents as sight/neighbor/sound targets for gameplay agents;
   - `CrowdWorld::ambient_view(id)` is a read-only presentation/debug API (never exposed inside deterministic sim hooks).
5. **Deterministic promotion (`Ambient → Gameplay`)**: When gameplay or proximity promotes an ambient agent into the
   gameplay tier (`promote_ambient_to_gameplay`), the engine allocates the next deterministic gameplay `CrowdAgentId`
   and initializes its position, heading, velocity, brain registers, RNG seed, and motion-tree state strictly from:
   - `placement_seed: u64` (the shared placement seed);
   - `ambient_slot: u32` (the ambient agent's deterministic placement index, lower 31 bits of its ambient ID);
   - `fixed_step_index: u64` (authoritative simulation tick);
   - `archetype_id: u16` and `placement_record` (initial spawn point/facing/generator params, or an explicit
     server-supplied authoritative `position_override: Option<Vec3>`).
   - **Rule**: The engine MUST NEVER copy client-local ambient position, velocity, phase, or brain state into a
     promoted gameplay agent. A dedicated test verifies that two clients with completely different ambient budgets
     (e.g., 100% vs 10% ambient cap, or GPU vs CPU ambient step) produce the **exact same `CrowdSimDigest`** after
     promoting ambient slot `k` at step `T`.

### 2.4 Presentation state (both tiers, ALWAYS outside the hash)

Skin palettes beyond the simulation pose (including `CrowdAnimator` shared-tier bucketed poses and exact-tier foot
locking visual corrections), GPU clip-texture evaluation (§ 7), animated octahedral impostors (§ 8), learned GPU cloth
(ADR-15602, § 9.1), LOD tier selection, mesh-to-impostor cross-fade dithering, and frustum/budget culling are always
presentation state and never enter `CrowdSimDigest`.

### 2.5 Testable determinism harness

Every simulation lane (`v096-crowd-brain`, `v096-crowd-perception`, `v096-crowd-motion-tree`, `v096-crowd-placement`,
`v096-crowd-integration`) MUST run the following automated test matrix (no wall-clock asserts):

1. **Repeatability**: Two runs of 300 fixed steps produce identical per-step `CrowdSimDigest`.
2. **Thread/chunk invariance**: `chunk = 0` (serial, 1 thread) == `chunk = 1` (4 threads) == `chunk = 64` (8 threads).
3. **Viewer/LOD invariance**: Viewer at `(0, 5, 0)` vs viewer at `(5000, 500, 5000)` produces identical `CrowdSimDigest`.
4. **Ambient isolation**: 0 ambient agents vs 5,000 ambient agents produces identical `CrowdSimDigest`.
5. **Ambient promotion determinism**: Two worlds with different ambient budgets and diverged client-local ambient
   positions promote ambient slot `k` at step `120` → identical `CrowdSimDigest` at steps `120..300`.
6. **Rollback round-trip**: Snapshot gameplay crowd state at step 150, step to 300 (recording digest `D300`), restore
   step-150 snapshot, replay inputs for steps 150..300 → digest equals `D300` bit for bit.

---

## 3. Batch SoA brain runtime and fuzzy decision graph (`regia_ai::crowd_brain`)

Lane: `v096-crowd-brain`. Format: `.crowdbrain.ron` v1 (`crowd-brain`, [docs/formats/crowds.md](../formats/crowds.md) § 2).

### 3.1 Architecture: Structure-of-Arrays (SoA) bank

Per-entity heap-allocated decision trees (`BehaviorTree`, `StateTree`, `UtilityReasoner`, `GoapAgent`) remain for hero
and promoted characters. For thousands of crowd agents, `CrowdBrainBank` stores all runtime state in contiguous,
cache-aligned SoA arrays indexed by dense slot `usize` (separate dense banks for `Gameplay` and `Ambient` tiers):

```rust
pub const MAX_BRAIN_VARS: usize = 16;
pub const MAX_BRAIN_INPUTS: usize = 32;
pub const MAX_BRAIN_TERMS: usize = 128;
pub const MAX_BRAIN_RULES: usize = 128;
pub const MAX_BRAIN_ADDITIVES: usize = 4;

pub struct CrowdBrainBank {
    // Per-agent identity & compiled brain index
    pub agent_ids: Vec<CrowdAgentId>,
    pub brain_indices: Vec<u16>,
    pub active: Vec<u8>,                 // 0 = suspended (promoted), 1 = active
    // Per-agent internal registers (16 fixed f32 slots, transposed SoA: [var][agent] or [agent * 16 + var])
    pub vars: Vec<[f32; MAX_BRAIN_VARS]>,
    pub next_vars: Vec<[f32; MAX_BRAIN_VARS]>,
    pub rng_state: Vec<u64>,             // SplitMix64 per agent for seeded fuzzy tie-jitter (opt-in)
    pub action_hold_steps: Vec<u32>,
    // Outputs written each brain step (disjoint per agent)
    pub out_action_id: Vec<u16>,
    pub out_desired_speed: Vec<f32>,
    pub out_heading_delta: Vec<f32>,     // radians/step turn bias
    pub out_goal_mode: Vec<SteeringGoalMode>,
    pub out_goal_pos: Vec<[f32; 3]>,
    pub out_additive_weights: Vec<[f32; MAX_BRAIN_ADDITIVES]>,
    // Compiled brain templates
    pub brains: Vec<CompiledCrowdBrain>,
}
```

Storing `vars` and `next_vars` as double-buffered arrays ensures parallel chunks never observe partial writes from
other agents during the same step. No `String` keys, `HashMap` lookups, or heap allocations occur during `step()`.

### 3.2 Input channels

Every `.crowdbrain.ron` input binds to a compiled `BrainInputChannel` resolved once at compile time:

| Category | Built-in channel name | Type / units | Source |
|---|---|---|---|
| Perception (§ 4) | `threat_distance` | `f32` meters (`f32::MAX` clamped to `1e4` when none) | `CrowdPerceptionOutput` |
| Perception | `threat_bearing_rad` | `f32` radians `[-π, π]` relative to facing | `CrowdPerceptionOutput` |
| Perception | `threat_confidence` | `f32` `[0, 1]` | `CrowdPerceptionOutput` |
| Perception | `has_sight_target` | `f32` `0.0` or `1.0` | `CrowdPerceptionOutput` |
| Perception | `ally_density` | `f32` count within neighbor radius | `CrowdPerceptionOutput` |
| Perception | `crowd_density` | `f32` total neighbors within radius | `CrowdPerceptionOutput` |
| Perception | `nearest_neighbor_dist` | `f32` meters | `CrowdPerceptionOutput` |
| Perception | `sound_intensity` | `f32` `[0, 1]` | `CrowdPerceptionOutput` |
| Perception | `sound_bearing_rad` | `f32` radians `[-π, π]` | `CrowdPerceptionOutput` |
| Perception | `has_sound` | `f32` `0.0` or `1.0` | `CrowdPerceptionOutput` |
| Blackboard / State | `health_norm` | `f32` `[0, 1]` (register slot 0 by convention) | Gameplay / `CrowdBrainBank::set_var` |
| Blackboard / State | `stamina_norm` | `f32` `[0, 1]` (slot 1) | Gameplay / feedback |
| Blackboard / State | `morale` | `f32` `[0, 1]` (slot 2) | Gameplay / feedback |
| Blackboard / State | `alertness` | `f32` `[0, 1]` (slot 3) | Brain feedback |
| Blackboard / State | `time_in_action` | `f32` seconds (`action_hold_steps * fixed_step`) | `CrowdBrainBank` |
| Blackboard / State | `action.<name>` | `f32` `0.0` or `1.0`: whether the current action is `<name>` | `CrowdBrainBank` |
| Blackboard / State | `goal_mode.<Mode>` | `f32` `0.0` or `1.0`: whether the current goal mode is `<Mode>` | `CrowdBrainBank` |
| Blackboard / State | `var.<name>` | `f32` (slots `4..16`, mapped at compile time) | Gameplay / squad / brain feedback |
| Goal | `goal_distance` | `f32` meters | Steering state |
| Goal | `goal_bearing_rad` | `f32` radians `[-π, π]` | Steering state |
| Goal | `has_goal` | `f32` `0.0` or `1.0` | Steering state |
| Goal | `at_goal` | `f32` `0.0` or `1.0` | Steering state |
| Goal | `formation_offset_dist` | `f32` meters | Formation / steering state |
| Terrain | `slope_deg` | `f32` degrees `[0, 90]` | Ground sample (§ 5.5) |
| Terrain | `height_y` | `f32` meters | Ground sample |
| Terrain | `nav_area_cost` | `f32` multiplier (`>= 1.0`) | NavMesh / `NavGrid` |
| Terrain | `cover_available` | `f32` `0.0` or `1.0` | Nearby `SmartObject` / cover query |

Non-finite input values are sanitized to `0.0` before fuzzification.

`action.<name>` and `goal_mode.<Mode>` read the action and the mode the agent has at the start of the brain step, before
that step commits to a new one. `<name>` is `locomotion` or an action a rule votes for; the loader refuses any other name
with `crowd_brain_invalid`.

### 3.3 Membership functions (fuzzification)

Each input variable defines one or more named linguistic terms (e.g., `threat_distance` → `close`, `mid`, `far`). All
membership functions return a degree `μ ∈ [0.0, 1.0]` computed with deterministic IEEE-754 `f32` operations:

- **`Triangular { a, b, c }`** (`a <= b <= c`): linear rise on `[a, b]`, linear fall on `[b, c]`, `1.0` at `b` (when
  `a == b` or `b == c`, vertical shoulder is handled without division by zero).
- **`Trapezoid { a, b, c, d }`** (`a <= b <= c <= d`): linear rise `[a, b]`, plateau `1.0` on `[b, c]`, linear fall `[c, d]`.
- **`RampUp { a, b }`** (`a < b`): `0.0` for `x <= a`, `(x - a) / (b - a)` on `(a, b)`, `1.0` for `x >= b`.
- **`RampDown { a, b }`** (`a < b`): `1.0` for `x <= a`, `(b - x) / (b - a)` on `(a, b)`, `0.0` for `x >= b`.
- **`Gaussian { mean, sigma }`** (`sigma > 0`): `det_exp(-0.5 * ((x - mean) / sigma)^2)` using `regia_core::math::det_exp`.
- **`Constant(v)`**: `det_clamp(v, 0.0, 1.0)`.

At evaluation time, a compiled brain evaluates all unique terms once into a stack-allocated scratch array
`mu: [f32; MAX_BRAIN_TERMS]` (512 bytes on the stack, zero heap traffic).

### 3.4 Rule evaluation

Rules are stored in a flat array (`CompiledRule`) in declaration order (up to `MAX_BRAIN_RULES = 128`). Each rule has:
- An antecedent expression compiled to flat postfix / RPN bytecode (`Op::PushTerm(u8)`, `Op::Not`, `Op::AndMin`,
  `Op::AndProd`, `Op::OrMax`, `Op::OrProbSum`) evaluated on a 16-deep stack (`[f32; 16]`).
  - `Not(a) = 1.0 - a`
  - `AndMin(a, b) = det_min(a, b)` (Zadeh T-norm, default)
  - `AndProd(a, b) = a * b` (Algebraic product T-norm)
  - `OrMax(a, b) = det_max(a, b)` (Zadeh S-norm, default)
  - `OrProbSum(a, b) = a + b - a * b` (Probabilistic S-norm)
- A rule weight `weight: f32 ∈ [0.0, 10.0]` (default `1.0`).
- Firing strength: `strength = antecedent_degree * weight`.
- One or more consequents targeting scalar outputs, discrete outputs, or feedback registers (`var.<name>`).

### 3.5 Defuzzification

Each output channel uses the method specified in `.crowdbrain.ron`:

1. **Continuous scalar outputs** (`desired_speed`, `heading_delta`, `additive_weights[k]`, feedback `var.<name>`):
   - **`SugenoWeightedAverage`** (default; Takagi-Sugeno zero-order): each consequent carries a constant value `c_r`.
     Accumulates `num += strength * c_r`, `den += strength` in rule declaration order. Output = `num / den` if
     `den > 1e-6`, else `output.default_value`, clamped to `[output.min, output.max]`.
   - **`MamdaniCentroid16`** (Mamdani 1975 discrete centroid): each output term is pre-sampled at compile time onto
     `16` uniform bin centers `x_0 .. x_15` spanning `[output.min, output.max]`. For each rule targeting term `t`,
     clips `clipped[i] = det_max(clipped[i], det_min(strength, term_samples[t][i]))` for `i in 0..16`. Defuzzified
     value = `sum(clipped[i] * x_i) / sum(clipped[i])` (falling back to `default_value` when sum `<= 1e-6`).
   - **Feedback registers (`var.<name>`)**: support `Assign` (write defuzzified value) or `RatePerSecond`
     (`var_next = clamp(var + defuzzified * fixed_step, min, max)`), allowing smooth alertness rise/decay, stamina
     drain, or morale recovery without custom Rust code.
2. **Discrete outputs** (`action_id`, `steering_goal_mode`):
   - **`WinnerTakeAll`**: for each candidate class `k`, accumulates `score[k] = det_max(score[k], strength)` (or
     `Sum` when configured). The agent's currently active `action_id` receives `+commitment_bonus` (default `0.05`,
     preventing 1-step chattering at fuzzy boundaries). Winner is the class with the highest score; exact ties break by
     lowest declaration index. When `max_score <= min_activation` (default `0.01`), the output holds its current value
     (or `default_action`).
   - `SteeringGoalMode`: `Hold` (0), `FollowTarget` (1), `FleeTarget` (2), `FollowFlowField` (3), `MoveToGoal` (4),
     `HoldFormation` (5), `SeekSmartObject` (6).

### 3.6 Performance target & instrumentation

- **Target**: **≥ 10,000 agents/ms** on one desktop CPU core (≤ 1.0 ms for 10,000 agents running a benchmark brain with
  12 inputs, 36 membership terms, 24 rules, and 6 outputs in release mode, single thread).
- **Parallel scaling**: `CrowdBrainBank::step_parallel(chunk_size)` splits agents into disjoint chunks via
  `regia_core::tasks::par_chunks_mut` (identical result for `chunk_size = 0, 1, 16, 64, 256`).
- **Profiling spans**: `tracing::info_span!("crowd.brain_step", agents = n)` and per-chunk `tracing::trace_span!("crowd.brain_chunk")`.
- **Debug explanation**: `CrowdBrainBank::explain(agent_id, &inputs) -> BrainExplainReport` (allocates only on demand
  for `crowd.brain_inspect` and the editor Brain Inspector; never called in the hot loop).

---

## 4. Batched crowd perception (`regia_ai::crowd_perception`)

Lane: `v096-crowd-perception`.

Existing `regia_ai::perception_system::PerceptionPlugin` walks `(agent, target)` pairs per ECS entity and maintains
per-entity `Vec<Stimulus>` components — great for 10–100 hero AI entities, too heavy for 10,000 crowd agents.
`CrowdPerception` provides a batched, zero-per-step-allocation perception pipeline that reuses `regia_ai`'s core
predicates (`in_sight_cone`, `sight_holds`, `Attitudes`, `HearingEvent`) and bridges ECS `Perceivable` targets.

### 4.1 Deterministic 2D spatial hash (`CrowdSpatialHash`)

- **Grid**: Uniform XZ grid with cell size `cell_size_m` (default `4.0 m`, configurable `1.0..=64.0 m`). Cell coord
  `cx = (x / cell_size_m).floor() as i32`, `cz = (z / cell_size_m).floor() as i32`.
- **Flat CSR layout (zero `HashMap`)**:
  1. Each active gameplay crowd agent (and each ECS `Perceivable` entity, sorted by spawn order / entity index) emits
     `(cell_key: u64, entry_index: u32)` where `cell_key = ((cx as u32 as u64) << 32) | (cz as u32 as u64)` (offset by
     `0x8000_0000` so signed coordinates sort monotonically).
  2. Radix-sort or unstable-sort by `(cell_key, entry_index)` in a reusable scratch buffer.
  3. Build compact sorted `unique_cells: Vec<(u64, u32, u32)>` `(cell_key, start_offset, count)`.
- **Lookup**: Binary search `unique_cells` (or small fixed open-addressing index table pointing into `unique_cells`
  rebuilt each step with deterministic linear probing — O(1) lookup, still visiting entries in sorted `entry_index`
  order!).
- **Determinism**: Every cell's entry list is strictly sorted by `(is_ecs_entity, id)`. Visiting a 3×3 or `r`-cell
  window in row-major `(dz, dx)` order always visits candidates in the exact same order across threads and runs.

### 4.2 Batched neighbor & density query

For each gameplay crowd agent (parallel over disjoint output slots):
- Query spatial hash cells within `neighbor_radius_m` (default `6.0 m`, capped at `3` cells per axis).
- Count total neighbors (`crowd_density`), same-team / friendly neighbors (`ally_density`, using `Attitudes`), and
  record the nearest neighbor distance (`nearest_neighbor_dist`) and nearest-ally bearing.
- Collect up to `MAX_CROWD_NEIGHBOURS_PERC = 8` closest neighbors `(id, pos, vel, radius)` sorted by
  `(dist_sq.total_cmp, id)` — directly reusable by local ORCA avoidance (§ 9.2) so neighbor search runs **once** per
  step, not twice!

### 4.3 Batched sight cone with budgeted occlusion

1. **Candidate gather (parallel)**: For each agent, scan spatial hash cells within `effective_lose_radius` (from
   `regia_ai::perception_hysteresis::SightRanges`). Filter candidates by:
   - `Attitudes::get(agent.team, target.team)` passing the agent's `AttitudeFilter` (hostile by default);
   - `regia_ai::perception_hysteresis::sight_holds(eye, forward, target_pos, ranges, is_currently_remembered)` (uses
     `det_cos`, acquire cone vs wider lose cone);
   - Keep up to `2` highest-priority in-cone candidates per agent (nearest first, tie-break by id; current remembered
     target gets `1.25×` stickiness weight matching `CURRENT_TARGET_STICKINESS` in `perception_system.rs`).
2. **Budgeted occlusion pass (deterministic sequential cursor)**:
   - Global budget: `max_occlusion_checks_per_step: u32` (default `256`, configurable via `CrowdPerceptionConfig` and
     `crowd.budget_set`).
   - An agent needs an occlusion check if it has an in-cone candidate AND its cached occlusion result for that target
     has expired (`age >= occlusion_ttl_steps`, default `6` steps) or the target changed.
   - Starting from `occlusion_cursor`, walk gameplay agents in ascending slot order (wrapping once), spending 1 budget
     unit per occlusion test until the budget is exhausted or all needy agents are tested; advance `occlusion_cursor`
     past the last tested agent.
   - **Occlusion backend**:
     - If a `regia_nav_det::NavGrid` resource is registered and `use_det_grid_los` is enabled (default `true` when
       present): test `NavGrid::los(profile, from_cell, to_cell, los_max_cost, 0)` — integer DDA, bit-exact across
       platforms, ~50 ns per check.
     - Otherwise: test `regia_physics::WorldQueries::raycast(eye, dir, dist, filter)` (ignoring sensors and self/target
       colliders, matching `perception_system.rs`).
     - If neither `NavGrid` nor `PhysicsWorld` exists (headless AI-only unit tests): sight line is unobstructed.
3. **Memory & decay**: When a target is confirmed clear, set `sight_confidence = 1.0`, `sight_memory_steps = 0`, store
   target ID, distance, and relative bearing (`det_atan2`). Each fixed step without a fresh clear hit, increment
   `sight_memory_steps` and multiply `sight_confidence` by `confidence_after_tick` (`det_powf(0.5, 1.0 / half_life)`).
   Drop target when `sight_memory_steps >= sight_memory_max_steps` (default `90` steps = 3 s at 30 Hz).

### 4.4 Batched sound events by radius

- Reads `regia_ai::HearingEvent` messages (shared with existing AI) and `CrowdSoundEvent { position, radius, intensity, team, source_agent }`.
- Queues up to `MAX_CROWD_SOUNDS_PER_STEP = 128` events per fixed step (deterministic arrival order).
- **Inverted spatial query**: For each sound event `e`, query spatial hash cells overlapping `[e.pos.xz - r, e.pos.xz + r]`.
  For each gameplay agent in those cells whose `Attitudes` filter accepts `e.team` and whose 3D distance
  `d <= min(e.radius, agent.hearing_radius)`:
  - Compute attenuated intensity `atten = e.intensity * (1.0 - d / e.radius).max(0.0)`.
  - If `atten > agent.best_sound_intensity` (ties broken by earlier event index), record `sound_intensity`,
    `sound_bearing` (relative to agent yaw via `det_atan2`), and `sound_distance`.
- Sound memories decay over `sound_decay_steps` (default `30` steps) so brains can react to transient gunshots or
  explosions across multiple ticks.

---

## 5. Motion tree and terrain adaptation on `CrowdAnimator` (`regia_animation::crowd_motion`)

Lane: `v096-crowd-motion-tree`. Format: `.motiontree.ron` v1 (`crowd-motion-tree`,
[docs/formats/crowds.md](../formats/crowds.md) § 3).

### 5.1 Extending `CrowdArchetype` and `CrowdAnimator`

Spec 85 § 3 evaluates a single speed-indexed gait blend per archetype. This section adds a lightweight, deterministic
**Motion Tree** directly onto `CrowdArchetype` / `CrowdAnimator`:

- **Zero regression**: `CrowdArchetype::new` and `CrowdArchetype::retargeted` work unchanged; an archetype without an
  attached `CrowdMotionTree` has one implicit state (`id = 0`, `StateKind::Locomotion`) and produces the exact same
  poses and `CrowdAnimator::digest()` as Spec 85 § 3.
- **Attaching a motion tree**: `CrowdArchetype::with_motion_tree(self, tree: CrowdMotionTree) -> Result<Self, CrowdError>`
  validates every referenced clip name, bone mask joint name, and sync marker against the archetype's skeleton and clip
  bank.

### 5.2 Action states

A `CrowdMotionTree` defines up to `MAX_MOTION_STATES = 64` named states (`u16` index):

- **`Locomotion`**: evaluates the archetype's existing speed-indexed `CrowdGait` blend with stride matching (Spec 85 § 3).
- **`Action`**: plays one clip (or a weighted set of **variants**, e.g. `idle_a`, `idle_b`, `idle_c`, `sit`, `talk`,
  `cheer`, `salute`, `take_cover`, `fire`, `stagger`, `hit_react`), with:
  - `looping: bool` (`true` wraps phase in `[0, 1)`; `false` clamps at `1.0` and either holds (`OnFinish::Hold`) or
    auto-transitions to `OnFinish::TransitionTo(state_id)`).
  - `speed: f32` (playback rate multiplier, finite, `> 0`).
  - `variant_pick`: deterministic SplitMix64 draw from `(agent_id, transition_counter)` weighted by variant weights when
    entering the state (stored in `active_variant: u8`, included in `CrowdSimDigest`).
  - `ground_pin`: `Inherit` (default, removes ground travel per Spec 85 § 3.2) or `None`.
  - `allow_foot_lock: bool` (`true` for locomotion/standing states, `false` for sit/prone/fall actions).

### 5.3 Transitions and sync points

Transitions are declared as `(from: StateSelector, to: StateId, duration_s: f32, curve: BlendCurve, sync: SyncMode, exit_time: Option<f32>)`:

- `StateSelector`: `State(u16)` or `Any` (wildcard, lowest priority; explicit `from -> to` wins over `Any -> to`).
- `BlendCurve`: `Linear` or `Smoothstep` (`t * t * (3.0 - 2.0 * t)`).
- `SyncMode`:
  - `None`: target state starts at phase `0.0`.
  - `NormalizedPhase`: target state starts at the source state's current normalized phase `φ`.
  - `Marker(group_name)`: clips carry sorted named `SyncMarker`s (e.g., `left_foot`, `right_foot`, same concept as
    `regia_animation::sync::SyncMarker`). On transition, compute the source's normalized fraction between its bracketing
    markers `(M_prev, M_next)` and start the target state at the identical fraction between its matching `(M_prev, M_next)`
    markers. Falls back to `NormalizedPhase` if either clip lacks the marker pair.
- **No chained cross-fade heap allocation**: Only one active transition (`prev_state -> current_state`) is tracked per
  agent. If a new transition triggers mid-blend, the state with higher current blend weight becomes `prev_state`
  (inertialized/snapped start phase preserved) and the new target becomes `current_state`, keeping per-agent state
  fixed-size (40 bytes).

### 5.4 Additive layers

A motion tree defines up to `MAX_ADDITIVE_LAYERS = 16` named additive layers (e.g., `aim_rifle`, `fire_recoil`,
`head_look`, `wounded_limp`, `wave_arm`). At most `MAX_CROWD_ADDITIVE_LAYERS = 4` may be active simultaneously per
agent (driven by brain `out_additive_weights` or game code `CrowdAnimator::set_additive`):

- **Precomputed delta**: At `with_motion_tree` time, each additive clip's reference pose (frame 0 or archetype bind
  pose) is stored so evaluation computes `Pose::delta_into` and applies `Pose::additive_from` (or masked
  `Pose::masked_blend_from` when `layer.mode == Override` with a per-joint bone mask `mask: Vec<f32>` built from joint
  names + child subtree expansion).
- **Phase advance**: Each active layer advances its own normalized phase at `fixed_step * layer.speed / clip.duration`.

### 5.5 Preserving pose sharing

Pose sharing is critical for CPU cost on tiers 1–2. `KeyId::Shared` (in `regia_animation::crowd`) is extended as:

```rust
enum KeyId {
    Shared {
        archetype: u32,
        state: u16,          // current_action (0 = locomotion)
        variant_or_gait: u16,// gait index for locomotion, variant index for action
        weight_q16: u8,      // gait weight or transition blend_t quantized to 0..=16
        prev_state: u16,     // u16::MAX when not transitioning
        phase_bucket: u16,   // quantized 0..phase_buckets
        buckets: u16,
        additive_key: u32,   // packed (layer_id: u8, weight_q8: u4, phase_bucket: u8), 0 when none
    },
    Exact(u32),
}
```

Rules for shared tiers (`phase_buckets > 0`):
- Steady locomotion (`state == 0`, no transition, no additive): `prev_state = u16::MAX`, `additive_key = 0` — identical
  key cardinality to Spec 85 § 3!
- Active transitions quantize `blend_t` to 8 buckets (`0..=8`) and share `(state, prev_state, blend_bucket, phase_bucket)`.
- Active additives on shared tiers quantize the strongest active additive layer's weight to 8 buckets (`1/8` steps) and
  phase to `min(phase_buckets, 16)` buckets; exact tiers (tier 0) evaluate all 4 active additive layers at exact weights
  and phases.
- Result: shared-tier pose cache hit rate stays ≥ 70% even in mixed-action crowds.

### 5.6 Terrain adaptation on all tiers

Every agent receives an optional per-step `CrowdGroundSample { height_y: f32, normal: Vec3 }` (default `normal = Vec3::Y`):

1. **Slope lean (all tiers, CPU + GPU)**:
   - Compute agent forward `f = (sin(yaw), 0, -cos(yaw))` and right `r = (cos(yaw), 0, sin(yaw))` (or archetype forward
     rotated by `det_yaw_quat(yaw)`).
   - Target pitch `pitch_tgt = det_atan2(n.dot(f), n.y.max(1e-4))` and roll `roll_tgt = det_atan2(n.dot(r), n.y.max(1e-4))`,
     each clamped to `[-max_slope_lean_rad, +max_slope_lean_rad]` (default `20°`).
   - Smooth each step: `alpha = 1.0 - det_exp(-slope_smooth_hz * fixed_step)` (default `10 Hz`),
     `slope_pitch += (pitch_tgt - slope_pitch) * alpha`, `slope_roll += (roll_tgt - slope_roll) * alpha`.
   - Application:
     - **CPU tiers (0–2)**: rotate the hips joint by `pitch_scale * slope_pitch` and counter-rotate the spine/chest
       by `-counter_lean_scale * slope_pitch` (default `0.5`, keeping torso upright on slopes while pelvis conforms).
     - **GPU clip-texture tier (§ 7)**: pack `(slope_pitch, slope_roll, pelvis_drop)` into the per-instance GPU struct
       so `crowd_pose_eval.wgsl` applies the same hips/spine adjustment on the GPU!
     - **Impostor tier (§ 8)**: tilt the impostor card root/billboard normal slightly or shift vertical pivot by
       `pelvis_drop` so distant agents sit flush on hills without floating.
2. **Pelvis drop (all tiers)**:
   - `slope_sin = (1.0 - n.y.clamp(0.0, 1.0).powi(2)).sqrt()` (using `regia_detsim::math::sqrt` or `det_sin(slope_angle)`).
   - `drop_tgt = det_clamp(stance_span_m * hip_ratio * slope_sin, 0.0, max_pelvis_drop_m)` (defaults: `stance_span_m = 0.45 m`,
     `max_pelvis_drop_m = 0.25 m`, matching `FootIkSettings::max_pelvis_drop`).
   - Smoothed at `slope_smooth_hz` and subtracted from the hips/root translation Y on all tiers.
3. **Exact tiers (tier 0)**: retains the existing two-bone `lock_feet` (`regia_animation::crowd`) and additionally
   adjusts each planted foot's Y target to the local ground plane `(height_y, normal)` at the foot's world XZ, clamped
   to `FootIkLeg::max_reach_offset` (`0.35 m`).

### 5.7 Building an archetype from files

A `.crowdarchetype.ron` v1 (`crowd-archetype`, [docs/formats/crowds.md](../formats/crowds.md) § 6) names everything a
`CrowdArchetype` is built from, so an archetype needs no code. The build runs in this order and stops at the first error:

1. Load `skeleton`, then each entry of `clips` from its `source`. A missing `take` needs a file with exactly one take.
2. Build the gaits in `gaits` order. `Fixed(v)` takes `v`; `Auto` takes the clip's root motion distance over its duration
   and is refused for a clip without root motion.
3. Attach `motion_tree` with `with_motion_tree` (§ 5.1). `sync_markers` of the archetype replace the tree's list when they
   are not empty.
4. Cook `.crowdbake.bin` (§§ 7, 8) with the settings in `bake`. The source hash covers the archetype file, the skeleton,
   the clips and, with `impostor: true`, the meshes and `tint_mask`.

`meshes`, `brain` and `tags` belong to placement and rendering: the level-of-detail list goes to the renderer, `brain` is the
default for agents of this archetype, and `ByTag` in a `.crowdplace.ron` selects by `tags`. A placement's own `brain` and
`motion_tree` win over the archetype's.

---

## 6. Placement system (`regia_framework::crowd_placement`, `regia_procgen`, `regia_editor`)

Lane: `v096-crowd-placement`. Format: `.crowdplace.ron` v1 (`crowd-place`, [docs/formats/crowds.md](../formats/crowds.md) § 4).

### 6.1 Deterministic placement pipeline

`evaluate_placement(asset: &CrowdPlacementDef, seed_override: Option<u64>, ground: &dyn PlacementGround, splines: &dyn PlacementSplines, formations: &dyn PlacementFormations) -> Result<CrowdPlacementResult, CrowdPlaceError>`:

- Uses `seed = seed_override.unwrap_or(asset.seed)`.
- Processes `generators` in declared order, then `locators` in declared order.
- Each generator `g` creates an independent deterministic PRNG `SplitMix64(mix(seed, g as u64))`, so editing generator
  `g + 1` never disturbs points produced by generator `0..=g`.
- Produces a deterministic `Vec<CrowdSpawnRecord>`:
  `{ position: Vec3, yaw: f32, archetype: String, brain: Option<String>, motion_tree: Option<String>, tier: CrowdAgentTier, initial_action: Option<String>, initial_phase: f32, scale_ratio: f32, tags: Vec<String>, slot_seed: u64 }`.
- **De-duplication & minimum spacing**: A deterministic spatial hash enforces `min_spacing_m` (default `0.75 m`) across
  all generated points (earlier generator / explicit locator wins; explicit locators may set `ignore_spacing: true`).
- **Ground snapping** (`SnapMode`):
  - `Terrain`: queries heightfield height and surface normal at `(x, z)`; rejects points steeper than `max_slope_deg`
    (default `35°`) or below `min_height_y` / above `max_height_y`.
  - `NavMesh`: calls `NavQuery::find_nearest` within `snap_extents` (default `[1.0, 2.0, 1.0]`); rejects off-mesh points
    or excluded nav areas.
  - `DetGrid`: checks `NavGrid::passable(profile, cell)` and snaps Y to `NavGrid` ground height.
  - `None`: keeps authored Y (e.g., stadium seating tiers or multi-story decks).
- **ID assignment**: Records are partitioned stably into `Gameplay` first (assigned `CrowdAgentId(0..n_gp)`) and
  `Ambient` second (assigned `CrowdAgentId(AMBIENT_ID_BIT | 0..n_amb)`), guaranteeing § 2.1's invariant.

### 6.2 Generator kinds

1. **Area / Polygon with density map (`GeneratorKind::Area`)**:
   - Closed 2D XZ polygon (`vertices: Vec<[f32; 2]>`, validated simple / non-degenerate using `regia_procgen::polygon::PolygonData`).
   - `count: Option<u32>` or `density_per_m2: f32`, optional `density_map: Option<DensityMapRef>` (a grayscale texture or
     procedural weight mask mapped over polygon AABB or explicit world bounds; sampled bilinearly with `det_clamp`,
     rejection-sampled against uniform PRNG draw `u < density_sample`).
   - Sampling pattern: `BridsonPoisson` (Bridson 2007 fast Poisson-disc sampling with `k = 30` candidates, deterministic
     active-list pop order) or `JitteredGrid(cell_m, jitter)` with `jitter` in `[0, 1]`.
   - Facing rule: `Random`, `FixedYaw(deg)`, `FacePoint([x, y, z])`, or `AlignSlopeDownhill`.
2. **Path / Spline (`GeneratorKind::Spline`)**:
   - References a scene `Spline` entity by name/GUID or inline `Vec<SplineControlPoint>` (`regia_scene::spline`).
   - `spacing_m: f32` (or `count: u32`), `band_width_m: f32` (lateral spread across the spline, default `0.0` = single
     file), `lateral_spacing_m: f32`, `jitter_m: f32`, `start_m` / `end_m` trim.
   - Facing rule: `AlongTangent`, `OppositeTangent`, `LeftNormal`, `RightNormal`, `Random`.
3. **Grid (`GeneratorKind::Grid`)**:
   - `origin: [f32; 3]`, `yaw_deg: f32`, `rows: u32`, `cols: u32`, `row_spacing_m: f32`, `col_spacing_m: f32`,
     `position_jitter_m: f32`, `yaw_jitter_deg: f32`, `occupancy: f32` (`0..=1` keep probability per cell).
4. **Formation (`GeneratorKind::Formation`)**:
   - `anchor: [f32; 3]`, `yaw_deg: f32`, `member_count: u32` and a `source`: `Asset(path)` (loads an existing `.formation.ron`,
     `regia_ai::formation_asset::FormationFile`), `Ring(radius, spacing)`, `Line(spacing, row_length)` or `Wedge(spacing)`.
   - Maps `.formation.ron` slot `role` tags to archetype overrides (e.g. `"officer"` → officer archetype, untagged →
     trooper archetype).

### 6.3 Locators

- Authored inside `.crowdplace.ron`'s `locators: Vec<CrowdLocatorDef>` (`position`, `yaw_deg`, `archetype`, `tier`,
  `initial_action`, `smart_object_role: Option<String>`, `tags`, `ignore_spacing`).
- Also represented in scenes as an ECS component `CrowdLocator` (reflected, editable via standard transform gizmos in
  the editor viewport, serialized in `.level.ron` / `.prefab.ron` using existing reflected component serialization —
  **zero frozen scene format change**!).
- When `smart_object_role` is set, the integration pass links the spawned agent to the nearest matching unclaimed
  `SmartObjectSlot` (`regia_ai::smart_object::SmartObjectIndex`) within `2.0 m` (e.g., crew seated at consoles).

### 6.4 Archetype weighting & variation

Each generator picks an archetype via `ArchetypePick`:
- `Single(String)`
- `Weighted(Vec<(String, f32)>)` (deterministic cumulative weight draw from `slot_seed`)
- `ByTag(String)` (for formation roles or procgen point attributes)

Each spawned record also derives a deterministic `initial_phase ∈ [0, 1)` (preventing lockstep march synchronization
unless `sync_phase: true` is requested for parades) and an optional `scale_ratio ∈ [scale_min, scale_max]` (default
`[0.95, 1.05]`, applied via `InstanceBindPose` or instance transform scale).

### 6.5 Procgen node (`spawn.crowd`)

Added to `crates/regia_procgen/src/nodes/spawn.rs` alongside `spawn.mesh` and `spawn.prefab`:
- **Node ID**: `"spawn.crowd"`, category `"spawn"`.
- **Pins**: `in: POINTS` → `out: POINTS` (in-place passthrough, same pin spec as `spawn.mesh`).
- **Settings**: `pick` (reuses `parse_pick`: `Weighted | ByAttr(attr) | GroupThenWeighted(group_attr)`), `entries`
  (`[(archetype, brain?, motion_tree?, tier?, weight, key, group, initial_action?)]`), `tier` (`Gameplay | Ambient`,
  default `Ambient`), `placement_seed_salt: u64`, `write_attr` (default `"crowd_archetype"`), `target_layer`.
- **Output**: Emits a `CrowdSpawnSet` into `NodeCtx` output bundle (alongside `InstanceSet` and `PrefabSpawn`),
  consumed by `regia_framework::crowd_placement` when a procgen graph runs in the world or bakes.

### 6.6 Editor placement tool

Part of `regia_editor::crowd_place` (surfaced inside the Crowd panel § 9.6 and viewport tool palette):
- Interactive modes: **Select/Move Locator**, **Draw Area Polygon**, **Pick Spline**, **Place Grid**, **Place Formation**.
- Live deterministic gizmo preview (`CrowdPlacementGizmos`: gameplay agents in cyan arrows, ambient agents in amber
  arrows, polygon edges, locator cones) — updates immediately when dragging vertices, changing density, or clicking
  "Re-seed".
- Every edit pushes one undo command onto the editor `UndoStack`.
- Save/Load directly to `.crowdplace.ron` via canonical RON writer.
- Full agent parity via `editor.crowd_place_*` (§ 9.5).

---

## 7. GPU crowd animation from clip textures (`regia_render::crowd_gpu`)

Lane: `v096-crowd-gpu-anim`. Unparks Spec 85 § 9 ("GPU animation / vertex-animation textures") as **compute pose
evaluation from cooked bone-matrix clip textures** (ADR-15606 point 1.e, ADR-15611).

### 7.1 Why bone-matrix clip textures

Instead of baking per-vertex positions per frame (which explodes VRAM for 5,000-vertex characters and cannot switch mesh
LODs or blend two clips cleanly), Regia bakes each archetype's clips into a **joint-palette clip texture**:

- **Dimensions**: Width = `joint_count * 3` texels (3 `RGBA16F` or `RGBA32F` texels = 1 `JointMatrix` `Mat3x4`,
  48 bytes uncompressed / 24 bytes in `RGBA16F`, matching `crates/regia_render/src/skin.rs` row layout); Height = total
  sampled frames across all baked clips of the archetype (e.g., 60 joints × 3 = 180 px wide, 256 frames across 8 clips =
  256 px tall → **only 360 KiB** in `RGBA16F`, or 720 KiB in `RGBA32F`!).
- **Contents**: Each texel triple stores the final object-space skinning matrix `global_joint * inverse_bind_matrix`
  (or local/bind delta for additive clips).
- **Advantages**:
  - One tiny texture drives ALL mesh LODs of the archetype (LOD0, LOD1, LOD2);
  - Supports smooth runtime blending between two clips (`clip_a`, `clip_b`, `blend_weight`) plus 1 additive delta clip
    and procedural slope lean + pelvis drop right inside the compute shader;
  - Outputs directly into the renderer's existing packed `JointMatrix` storage buffer so existing GPU-driven
    **skinned instancing** (`crates/regia_render/src/frame/skinned_instancing.rs`, ADR-1368) draws thousands of mesh-tier
    crowd agents in **1 indirect draw call per `(archetype, mesh_lod, material)`** across depth prepass, shadows,
    forward color, and velocity!

### 7.2 Per-instance GPU data (`CrowdGpuInstance`, 64 bytes)

Uploaded once per frame for all visible GPU-animated mesh-tier crowd agents (both gameplay far-mesh tier and ambient
mesh tier; 2,000 agents = only 128 KiB/frame):

```wgsl
struct CrowdGpuInstance {
    // World transform (position + yaw quaternion or TRS; 32 bytes via separate object buffer or packed here)
    clip_a_offset: u32,       // first row in clip texture for clip A
    clip_a_frames: u32,       // frame count of clip A
    clip_b_offset: u32,       // first row for clip B (same as A if weight == 0)
    clip_b_frames: u32,       // frame count of clip B
    phase_a: f32,             // normalized phase [0, 1)
    phase_b: f32,             // normalized phase [0, 1)
    blend_weight: f32,        // 0..=1 from A to B
    palette_base: u32,        // destination offset in shared JointMatrix storage buffer
    add_clip_offset: u32,     // u32::MAX if no additive
    add_clip_frames: u32,
    add_phase: f32,
    add_weight: f32,          // 0..=1
    slope_pitch_roll: u32,    // pack2x16snorm(pitch / pi, roll / pi)
    pelvis_drop: f32,         // meters (>= 0)
    hips_joint: u32,          // joint index for slope/pelvis offset (u32::MAX = root)
    flags: u32,               // bit 0: looping_a, bit 1: looping_b, bit 2: has_prev_palette
}
```

### 7.3 Compute shader (`crowd_pose_eval.wgsl`)

- **Dispatch**: 1 thread per `(visible_gpu_agent, joint)`, workgroup size `64`.
- **Per-joint work**:
  1. Compute fractional frame `fa = phase_a * f32(clip_a_frames)` (wrapping if looping, clamping otherwise); fetch rows
     `f0` and `f1` (3 texels each) from `clip_texture` and linearly interpolate `Mat3x4` (`mix(m0, m1, fract(fa))`).
  2. If `blend_weight > 0.001`, sample `clip_b` identically and blend `m = mix(ma, mb, blend_weight)` (renormalizing the
     upper 3×3 basis rows/columns by reciprocal row length when `blend_weight` is non-trivial to avoid scale shrinkage).
  3. If `add_clip_offset != 0xFFFFFFFFu && add_weight > 0.001`, fetch additive delta `Mat3x4` and compose
     `m = compose_delta(m, m_add, add_weight)`.
  4. Apply `pelvis_drop` (subtract from translation Y) and `slope_pitch_roll` rotation matrix around hips pivot (pre-
     multiplied in object space) so far mesh agents tilt naturally on slopes matching CPU tiers (§ 5.6).
  5. Write final `JointMatrix` (`Mat3x4`, 3 × `vec4<f32>`) to `skin_palettes[palette_base + joint_index]`.
- **Execution order in frame graph**: Runs in the render graph right before `skin_compute` / depth prepass, after
  frustum culling has determined the visible GPU-mesh agent list.
- **Velocity / TAA motion vectors**: When `flags & 4 != 0` (mid-range visible agents), the previous frame's
  `CrowdGpuInstance` writes to the previous-frame palette slot (or the velocity pass falls back to rigid instance
  transform motion beyond `velocity_rig_distance_m`, default `40 m`, saving 50% compute bandwidth).

### 7.4 Downlevel / fallback path

On backends lacking `DownlevelFlags::COMPUTE_SHADERS` or with `< 4` storage buffers per compute stage (matching
`skin_compute::unsupported_reason`):
- GPU-animated mesh agents fall back cleanly to `CrowdAnimator`'s CPU pose-shared tier (with `phase_buckets = 16`,
  `interval = 4`) feeding the standard vertex-shader skinned instancing path — zero crash, zero black meshes.
- `CrowdGpuStats::fallback_reason: Option<String>` reports why compute was skipped.

### 7.5 Render tiers overview (how all 4 tiers fit together)

| Render tier | Default distance (Desktop 5080) | Default distance (Deck / Mobile) | Animation evaluation | Rendering path | Cloth (ADR-15602) |
|---|---|---|---|---|---|
| **T0: Promoted / Exact** | `0 .. 15 m` (promoted `<= 12 m`) | `0 .. 10 m` | Full `Animator` (promoted) or `CrowdAnimator` exact CPU + foot lock | Standard skinned mesh / compute skin twin | Learned GPU cloth (up to budget) → XPBD |
| **T1: Shared CPU** | `15 .. 30 m` | `10 .. 20 m` | `CrowdAnimator` shared pose buckets + slope/pelvis | GPU-driven skinned instancing (LOD0/LOD1) | XPBD LOD (up to budget) → skinned |
| **T2: GPU Clip Mesh** | `30 .. 65 m` | `20 .. 40 m` | `crowd_pose_eval.wgsl` from `.crowdbake.bin` clip texture | GPU-driven skinned instancing (LOD1/LOD2, 1 indirect draw/archetype) | Plain skinned clothing |
| **T3: Animated Impostor** | `65 .. 400 m` (cross-fade `60 .. 70 m`) | `40 .. 250 m` (cross-fade `35 .. 45 m`) | Sampled directly from `.crowdbake.bin` octahedral impostor atlas | `crowd_impostor.wgsl` indirect instanced cards | Baked into impostor + team tint mask |

Distance bands are configurable per quality preset and at runtime via `crowd.budget_set`.

---

## 8. Animated octahedral impostors (`regia_asset_pipeline::crowd_impostor`, `regia_render::crowd_impostor`)

Lane: `v096-crowd-impostors` (depends on `v096-crowd-spec` and `v096-crowd-gpu-anim`).

Builds directly on Regia's hemi-octahedral impostor math and deterministic CPU rasterizer
(`crates/regia_terrain/src/scatter/impostor.rs`, Cigolle et al. 2014, Castaño 2010) and card shader
(`crates/regia_terrain/src/gpu/impostor.wgsl`).

### 8.1 Offline bake (`regia_asset_pipeline::crowd_impostor`)

For each archetype baked into `.crowdbake.bin` (§ 5 of `docs/formats/crowds.md`):

1. **Selected clips & phase counts**: Each gait/action clip in the `.crowdarchetype.ron` may give
   `impostor_frames` (defaults: `idle = 2`, `walk = 8`, `run = 8`, one-shot/loop actions = `4..8`; max total
   impostor pose frames per archetype = `64` on desktop, `32` on mobile/Deck).
2. **Deterministic pose capture**: For each `(clip, frame_idx)`:
   - Evaluate the archetype's CPU `Pose` and `SkinPalette` at `phase = frame_idx / impostor_frames` (root-pinned,
     bind-scale);
   - CPU-skin the archetype's LOD1 (or LOD0) mesh vertices (`regia_render::skin::skin_position`);
   - Compute a **shared bounding sphere** `(center_y, radius)` covering the union of all baked pose frames of the
     archetype (so the billboard never scales/jumps when changing actions or phases!).
3. **Hemi-octahedral grid capture**:
   - Grid `G × G` view directions (`G = 8` desktop = 64 views; `G = 6` mobile/Deck = 36 views) using
     `hemi_oct_decode` (`y >= 0`, Y-up hemisphere).
   - Cell resolution `C × C` px per view (`C = 64` desktop → `512 × 512` per frame layer; `C = 32` mobile/Deck →
     `192 × 192` or `256 × 256` per frame layer).
   - Deterministic 2×2 supersampled orthographic software rasterizer (reusing `regia_terrain::scatter::impostor`
     rasterization, edge color dilation across transparent texels, and Castaño 2010 alpha-preserving mipmap chain down
     to `4 × 4` per view cell).
4. **Texture array layout (per pose frame = 1 array layer)**:
   - **Layer set A — Albedo + Coverage** (`RGBA8_UNORM_SRGB`, cooked to `BC7` on desktop / `ASTC 6x6` on Android & iOS):
     RGB = base albedo × 0.5 (allows bright values up to 2.0 matching `scatter/impostor.rs`), A = alpha coverage.
   - **Layer set B — Normal + Depth** (`RGBA8_UNORM`, cooked to `BC7` / `ASTC 6x6`):
     RGB = object-space unit normal `n * 0.5 + 0.5`, A = normalized depth offset along view ray `h * 0.5 + 0.5` in
     bounding radii from sphere center.
   - **Layer set C (optional) — Tint/Material Mask** (`R8_UNORM` or `BC4`, packed):
     `R` = faction/uniform tint mask `[0, 1]` (multiplied by per-instance RGBA team/clothing tint at draw time so 1
     impostor atlas renders many uniform colors/factions with zero extra VRAM), optional `G` = roughness override.
5. **VRAM budget**:
   - Desktop default: 32 pose frames × `512 × 512` × (BC7 albedo 256 KiB + BC7 normal/depth 256 KiB + mips 1.33×) ≈
     **21.3 MiB** per archetype (≤ 24 MiB bar).
   - Deck / Mobile default: 24 pose frames × `256 × 256` × (BC7/ASTC 64 KiB × 2 × 1.33×) ≈ **4.1 MiB** per archetype
     (≤ 8 MiB bar).
   - Fallback when block-compressed formats are unavailable (lavapipe / downlevel): raw `RGBA8` stored/decompressed on
     load.

### 8.2 Runtime GPU culling & indirect draw (`crowd_impostor_cull.wgsl` + `crowd_impostor.wgsl`)

- **GPU cull compute (`crowd_impostor_cull.wgsl`)**:
  - Reads compact `CrowdImpostorInstance` buffer (48 bytes/agent: `position: vec3<f32>`, `yaw: f32`, `scale: f32`,
    `archetype_clip: u32`, `phase: f32`, `pelvis_drop: f32`, `tint_rgba8: u32`, `fade_override: f32`, `pad: [u32; 2]`).
  - Performs frustum plane test against `(center, radius * scale)`, distance range `[fade_start_m, far_end_m]`, minimum
    projected pixel height (`min_pixels`, default `1.5 px`, smooth sink-out over `2× min_pixels`), and optional Hi-Z
    occlusion test (when two-phase occlusion is active).
  - Enforces the per-frame **impostor budget** (`max_impostors`) using atomic counter per archetype (prioritizing nearer
    distance buckets first so close impostors are never dropped in favor of horizon agents).
  - Emits compacted visible instance indices and populates `DrawIndirectArgs` (1 indirect draw call per archetype).
- **Card vertex & fragment shader (`crowd_impostor.wgsl`)**:
  - Camera-facing quad covering `radius * scale * 1.05` centered at `pivot + (0, center_y - pelvis_drop, 0) * scale`.
  - Transforms view ray into object space by inverse agent yaw (`det_yaw`), encodes with `imp_oct_encode`, computes the
    3 enclosing hemi-octahedral grid cells and barycentric weights `(w0, w1, w2)`.
  - **Temporal phase sampling**:
    - Computes `f = phase * clip_frames`, `layer0 = clip_base_layer + floor(f)`, `layer1 = clip_base_layer + ((floor(f) + 1) % clip_frames)`, `frac = fract(f)`.
    - **Desktop High/Medium**: blends `layer0` and `layer1` (6 texture taps total: 3-tap view blend × 2 phase frames, or
      3 taps on nearest-frame when `distance > temporal_blend_end_m`, default `120 m`, where 1-frame stepping is sub-pixel!).
    - **Deck / Mobile Low**: nearest phase frame (`round(f) % clip_frames`, 3-tap view blend only) — cuts texture
      bandwidth in half while staying smooth at impostor distances.
  - Applies per-instance tint masked by `tint_mask` (`mix(albedo, albedo * inst_tint, mask)`).
  - Applies parallax depth offset (`@builtin(frag_depth)` when supported, or depth-plane bias) and shades with the
    engine's forward lighting terms (sun + cascades, sky irradiance / hemisphere ambient, height fog, aerial
    perspective) matching the mesh tier's forward shader.

### 8.3 Mesh ↔ Impostor cross-fade & pop metric

- **Cross-fade band**: `[impostor_start_m, impostor_start_m + fade_width_m]` (default desktop `60..70 m`, Deck/Mobile
  `35..45 m`).
- Within the band, BOTH the GPU clip-texture mesh (`T2`) and the animated impostor (`T3`) draw with complementary
  screen-space ordered dithering (Bayer 4×4 or Interleaved Gradient Noise): mesh keeps pixels where `dither >= t`,
  impostor keeps pixels where `dither < t`, where `t = smoothstep(start, end, distance)`.
- **No hole, no double-overdraw darkening**: complementary dither masks ensure every screen pixel is covered by either
  mesh or impostor across the transition.
- **Pop metric (automated test oracle)**:
  - Render an archetype walking in place on a neutral lit stage at 11 distances spanning `[start - 2 m, end + 2 m]`,
    centering the camera on the agent with constant projected bounding box (or fixed FOV at the transition).
  - Compare mesh-only frame (`d = start - 1 m`, scaled to match projected height) vs impostor-only frame (`d = end + 1 m`):
    - **Silhouette IoU** (foreground alpha > 0.5): **≥ 0.85**.
    - **Cropped mean linear luminance delta** `|mean(L_mesh) - mean(L_imp)|`: **≤ 0.06** (6% linear).
  - Compare every adjacent pair of frames 1 m apart across the fade band `[start, end]`:
    - **Max per-meter RMS pixel delta** inside the dilated bounding box: **≤ 0.03** (in linear `[0, 1]` sRGB-decoded
      luminance).

### 8.4 Culling and agent budgets (`CrowdBudget`)

```rust
#[derive(Resource, Clone, Debug, PartialEq)]
pub struct CrowdBudget {
    pub max_visible_agents: u32,        // hard cap across all render tiers (Desktop 12000, Deck 4000, Mobile 1500)
    pub max_cpu_exact_agents: u32,      // T0 exact CPU (Desktop 64, Deck 16, Mobile 8)
    pub max_cpu_shared_agents: u32,     // T1 shared CPU (Desktop 256, Deck 64, Mobile 32)
    pub max_gpu_mesh_agents: u32,       // T2 GPU clip-texture mesh (Desktop 2000, Deck 500, Mobile 150)
    pub max_impostor_agents: u32,       // T3 animated impostors (Desktop 10000, Deck 3500, Mobile 1300)
    pub impostor_start_m: f32,          // default 60.0 (Deck 35.0, Mobile 25.0)
    pub fade_width_m: f32,              // default 10.0
    pub far_cull_m: f32,                // default 400.0 (Deck 250.0, Mobile 180.0)
    pub temporal_blend_end_m: f32,      // default 120.0 (Deck 0.0 = nearest)
    pub max_occlusion_checks_per_step: u32, // gameplay perception budget (default 256; synced across peers!)
}
```

Note: `max_occlusion_checks_per_step` is a **simulation** setting (must match across network peers for gameplay tier);
all render/LOD caps (`max_visible_agents`, `max_gpu_mesh_agents`, `max_impostor_agents`, distances) are purely
**presentation** settings and may differ freely across clients without affecting `CrowdSimDigest`.

---

## 9. Integration: cloth, steering, promotion, networking, agent surface, book, editor, and sample

Lane: `v096-crowd-integration` (depends on `v096-crowd-brain`, `v096-crowd-perception`, `v096-crowd-motion-tree`,
`v096-crowd-placement`, `v096-crowd-gpu-anim`, `v096-crowd-impostors`, `v096-crowd-formats`, and
`v096-cloth-character-integration` for the cloth chain).

### 9.1 Clothed crowd agents on the ADR-15602 fallback chain

Crowd archetypes with garments register their garment bindings with the ADR-15602 cloth fallback chain (no separate
crowd cloth solver):

1. **Promoted characters & T0 exact agents** (within `cloth_learned_radius_m` and under ADR-15602's per-frame GPU cloth
   time cap & agent count cap): run the **learned GPU cloth solver** (ADR-15602, cosmetic, outside state hash).
2. **T1 shared CPU agents** (or T0 agents beyond the learned-cloth cap, within `cloth_xpbd_radius_m`): fall back to
   **CPU XPBD cloth** (`regia_physics::cloth`) on the garment's LOD mesh (cosmetic when outside gameplay cloth).
3. **T2 GPU clip-texture mesh agents** (or when cloth GPU/CPU budget is full, or after a NaN guard demotion): fall back
   to **plain skinned clothing** driven by the same GPU clip-texture palette buffer (zero cloth simulation cost).
4. **T3 animated impostor agents**: garments are baked into the octahedral impostor atlas with team/garment tint masks.

Transitions between cloth tiers use ADR-15602's existing blend/guard hooks and never touch `CrowdSimDigest`.

### 9.2 Steering & navigation integration

Fixed-step execution order in `FixedUpdate` (deterministic chain):
1. `crowd_perception_step` (§ 4): rebuild spatial hash, neighbor/sight/sound → `CrowdPerceptionOutput`.
2. `crowd_brain_step` (§ 3): evaluate SoA fuzzy brains → `out_action_id`, `out_desired_speed`, `out_heading_delta`,
   `out_goal_mode`, `out_goal_pos`, `out_additive_weights`.
3. `crowd_steering_step`: translates brain outputs into `(position, velocity, yaw)` using the crowd's configured
   `CrowdSteeringBackend`:
   - **`NavMesh` (`regia_nav::NavCrowd`)**: updates agent `max_speed` and `set_target` when `out_goal_mode` or
     `out_goal_pos` changes (with hysteresis threshold `0.5 m` to avoid replanning every tick), steps `NavCrowd`, reads
     back `(position, velocity)` and polygon surface normal.
   - **`DetFlowField` (`regia_nav_det::flow::{FlowField, ClusterFlow}` + `regia_nav_det::crowd::Crowd`)**: samples
     `direction_at(pos)` for `FollowFlowField` (or direct vector to `out_goal_pos` / away from threat for
     `FollowTarget`/`FleeTarget`), applies `out_heading_delta` turn bias, runs `regia_nav::orca::orca_velocity_with_scratch`
     against the up-to-8 neighbors already gathered by § 4.2, integrates `pos += vel * fixed_step`, and clamps to passable
     `NavGrid` cells via `NavGrid::nearest_passable`. Scales to 10,000+ agents in O(N).
   - **`DirectKinematics`**: integrates desired velocity/heading directly over ground heightfield (used for ambient
     stands/pedestrians without navmesh overhead).
4. `crowd_motion_step` (§ 5): feeds `(position, velocity, yaw)`, `out_action_id`, `out_additive_weights`, and
   `CrowdGroundSample` into `CrowdAnimator::step()`.
5. `crowd_promotion_step` (`regia_framework::crowd_promotion`, § 9.3).
6. `crowd_sim_digest_update` (§ 2.2): updates `CrowdSimDigest` over gameplay agents only.

Presentation systems (`PostUpdate` / render extract, outside `FixedUpdate`):
- `crowd_tier_assign_and_cull`: assigns T0/T1/T2/T3 presentation tiers using viewer distance and `CrowdBudget`, builds
  `CrowdGpuInstance` and `CrowdImpostorInstance` buffers, and skips CPU pose/palette writeback for T2/T3 agents.
- Render graph executes `crowd_pose_eval.wgsl` → GPU-driven skinned instancing → `crowd_impostor_cull.wgsl` →
  `crowd_impostor.wgsl`.

### 9.3 Promotion and demotion with brain state

Extends `regia_framework::crowd_promotion` without breaking `CrowdHandoff`'s existing replicated shape (ADR-15611):

- Adds companion components `CrowdBrainHandoff` (`brain_id: u16`, `vars: [f32; 16]`, `action_id: u16`,
  `action_hold_steps: u32`, `goal_mode: u8`, `goal_pos: Vec3`) and `CrowdMotionHandoff` (`current_action: u16`,
  `action_phase: f32`, `additive_weights: [f32; 4]`).
- **On promote (Gameplay agent)**:
  1. Suspends the agent in `CrowdBrainBank`, `CrowdPerception`, and `CrowdAnimator`.
  2. Attaches `CrowdBrainHandoff` and `CrowdMotionHandoff` to the promoted link entity.
  3. Mirrors `vars[0..16]` and `action_id` into the promoted entity's `Blackboard` under keys `crowd_brain.<var_name>`
     and `crowd_brain.action` (when a `Blackboard` component is present) so BT/StateTree/Utility/GOAP picks up the
     exact alertness, morale, health, and goal state without resetting to idle.
  4. Maps `current_action` through `CrowdGaitTable` (extended with optional action-name targets) onto the promoted
     `Animator`.
- **On demote (back to Gameplay crowd)**:
  1. Reads updated `crowd_brain.<var_name>` keys from the entity's `Blackboard` (if modified while promoted) back into
     `CrowdBrainBank::vars` and resumes the agent in `CrowdBrainBank`, `CrowdPerception`, and `CrowdAnimator` at the
     demoted position/velocity/yaw and matching action state.
- **On promote (Ambient agent → Gameplay)**:
  1. Calls `promote_ambient_to_gameplay` (§ 2.3) first: deterministically spawns/initializes a gameplay crowd agent
     from `(placement_seed, ambient_slot, fixed_step_index)` and hides the ambient slot; then runs standard promotion
     onto that gameplay agent if immediate full-character promotion is requested.

### 9.4 Network tiers

- **Server-authoritative ECS replication** (feature `net`):
  - Gameplay agents replicate via existing `CrowdAgentLink` + LOD-cadence `Transform` (`publish_crowd_links`), plus
    optional compact `CrowdNetState { action_id: u16, goal_mode: u8, alertness_u8: u8 }` replicated only on change.
  - Ambient placements replicate only `CrowdAmbientSeed { placement_asset: String, seed: u64 }` once at spawn/join —
    zero per-agent bandwidth.
- **Deterministic lockstep** (`regia_net::lockstep`):
  - Only commander/player orders are exchanged; every peer steps gameplay crowds deterministically and includes
    `CrowdSimDigest` in `DesyncHash`. Ambient crowds remain outside `DesyncHash`.

### 9.5 Agent protocol surface (`crowd.*` and `editor.crowd_*`)

Existing methods remain unchanged: `crowd.promote`, `crowd.demote`, `crowd.promotion_status`, `anim.crowd_status`,
`nav.crowd_*`.

New runtime methods (in `regia_agent::schema::METHODS`, `book/agents/crowd-runtime.md`, `book/COVERAGE.md`):

| Method | Permission | Params | Result |
|---|---|---|---|
| `crowd.status` | `read` | `{}` | `{ step, sim_digest, gameplay_agents, ambient_agents, promoted_agents, archetypes, per_render_tier: { exact, shared, gpu_mesh, impostor, culled }, perception: { occlusion_checks_last_step, spatial_cells }, budget, gpu_fallback }` |
| `crowd.agent_get` | `read` | `{ agent: u32 }` | `{ id, tier, archetype, suspended, position, velocity, yaw, brain: { id, action, vars, desired_speed, heading_delta, goal_mode, goal_pos }, perception: { neighbors, ally_density, sight_target, sight_confidence, sound_intensity }, motion: { state, prev_state, blend_t, phase, gait, weight, slope_pitch_deg, slope_roll_deg, pelvis_drop_m, additives }, render_tier, cloth_tier }` |
| `crowd.brain_inspect` | `read` | `{ agent: u32 }` | `{ agent, brain_name, inputs: [{ name, value }], terms: [{ input, term, degree }], rules: [{ index, name, strength }], outputs: { action, desired_speed, heading_delta, goal_mode, vars_written } }` |
| `crowd.brain_set_var` | `play` | `{ agent?: u32, agents?: [u32], var: string, value: f32 }` | `{ updated: u32 }` (refuses ambient agents with `crowd_ambient_read_only`) |
| `crowd.set_goal` | `play` | `{ agent?: u32, agents?: [u32], mode: string, target?: [f32; 3], flow_field?: string }` | `{ updated: u32 }` |
| `crowd.trigger_action` | `play` | `{ agent?: u32, agents?: [u32], action: string, blend_s?: f32 }` | `{ updated: u32 }` |
| `crowd.spawn_placement` | `play` | `{ asset?: string, inline?: string, seed?: u64, tier?: "gameplay" \| "ambient" }` | `{ spawned_gameplay: u32, spawned_ambient: u32, first_gameplay_id?: u32, first_ambient_id?: u32, sim_digest: string }` |
| `crowd.promote_ambient` | `play` | `{ agent: u32, position?: [f32; 3] }` | `{ ambient_id: u32, gameplay_id: u32, sim_digest: string }` |
| `crowd.budget_get` | `read` | `{}` | `{ max_visible_agents, max_cpu_exact_agents, max_cpu_shared_agents, max_gpu_mesh_agents, max_impostor_agents, impostor_start_m, fade_width_m, far_cull_m, temporal_blend_end_m, max_occlusion_checks_per_step }` |
| `crowd.budget_set` | `play` | `{ ...any subset of CrowdBudget fields }` | `{ budget }` |
| `crowd.validate` | `read` | `{ path?: string, text?: string, format?: string }` | `{ path, ok, format, format_version, name, canonical, errors: [{ code, path, message }] }` (all five formats; `regia crowd check` runs the same check) |
| `crowd.bake_start` | `assets` | `{ archetype: string, output: string, grid?: u32, cell?: u32, compression?: "auto" \| "bc7" \| "astc6x6" \| "rgba8" }` | `{ job: string }` (async job; desktop-only, returns `crowd_bake_desktop_only` on Android/iOS) |
| `crowd.bake_status` | `read` | `{ job: string }` | `{ job, state: "running" \| "done" \| "failed", progress: f32, output?: string, bytes?: u64, vram_bytes?: u64, error?: string }` |

New editor parity methods (in `regia_editor::crowd_panel`, spec 23 § 3.9):

| Method | Permission | Params | Result |
|---|---|---|---|
| `editor.crowd_panel_state` | `read` | `{}` | `{ open, active_tab, selected_agent?, active_placement?, active_brain?, preview_enabled, gizmo_counts }` |
| `editor.crowd_place_add_generator` | `edit_scene` | `{ kind: "area" \| "spline" \| "grid" \| "formation", params: object }` | `{ generator_index, preview_count, undo_entry }` |
| `editor.crowd_place_add_locator` | `edit_scene` | `{ position: [f32; 3], yaw_deg?: f32, archetype?: string, tier?: string, action?: string }` | `{ locator_index, entity?, undo_entry }` |
| `editor.crowd_place_preview` | `edit_scene` | `{ seed?: u64, enabled?: bool }` | `{ seed, gameplay_count, ambient_count }` |
| `editor.crowd_place_save` | `assets` | `{ path: string }` | `{ path, bytes, generators, locators }` |

**Stable error codes** (all lowercase ASCII + digits + `_`, documented in `book/agents/crowd-runtime.md`):
`crowd_not_running`, `crowd_not_agent`, `crowd_ambient_read_only`, `crowd_tier_mismatch`, `crowd_unknown_archetype`,
`crowd_unknown_action`, `crowd_unknown_var`, `crowd_unknown_goal_mode`, `crowd_budget_invalid`, `crowd_brain_parse`,
`crowd_brain_version`, `crowd_brain_invalid`, `crowd_motion_parse`, `crowd_motion_version`, `crowd_motion_invalid`,
`crowd_place_parse`, `crowd_place_version`, `crowd_place_invalid`, `crowd_bake_magic`, `crowd_bake_version`,
`crowd_bake_invalid`, `crowd_archetype_parse`, `crowd_archetype_version`, `crowd_archetype_invalid`,
`crowd_bake_desktop_only`, `crowd_bake_unknown_job`, and from the file checks `crowd_file_format` (no crowd format has this
suffix or name) and `crowd_file_io` (the file cannot be read).

### 9.6 Editor Crowd panel (`Panel::Crowd`)

Dockable panel (`regia_editor::crowd_panel`, Window ▸ Crowd):
- **Overview & Budgets tab**: Live agent counts by tier and render tier, gameplay `CrowdSimDigest` hex display,
  `CrowdBudget` sliders, `crowd_lod` debug view toggle, pause/step shortcut.
- **Placement tab**: Load/create/save `.crowdplace.ron`, add/edit/remove Area/Spline/Grid/Formation generators and
  Locators, seed input + Re-seed button, viewport gizmo preview toggle, Spawn into PIE button.
- **Brain Inspector tab**: Pick any gameplay crowd agent in viewport or by ID, live view of every input channel,
  membership term bars (`[0, 1]`), active rule strengths sorted descending, defuzzified output values, and register
  overrides.
- **Motion Tree & Bake tab**: Inspect states/transitions/additives of a `.motiontree.ron`, trigger test actions on
  selected agent, start async `.crowdbake.bin` bake job with progress bar, and preview baked octahedral impostor atlas
  contact sheet.
- Every interactive widget registered in `regia_editor::agent_parity::ACTIONS` / `agent-parity-allow.ron`.

### 9.7 Book pages (Rule 8)

- New: `book/agents/crowd-runtime.md` (all new `crowd.*` and `editor.crowd_*` methods, JSON examples, determinism checks,
  error code table, example calls block).
- New: `book/user-guide/crowds.md` (designer guide covering brains, motion trees, placement, GPU animation, impostors,
  cloth fallback, and budgets).
- Updated: `book/agents/retarget-crowds.md` and `book/agents/crowd-promotion.md` (cross-links and `CrowdBrainHandoff`).
- Rows appended to `book/SUMMARY.md` and `book/COVERAGE.md`.

### 9.8 Sample (`samples/crowd_showcase`)

Built entirely from Regia-owned procedural/starter rigs, clips, and materials (zero third-party proprietary assets):
- **Crew zone** (gameplay tier, 120 agents): authored via locators and smart objects (`sit`, `talk`, `operate`, `walk`
  actions), proximity promotion into full characters near the camera/player pawn, near agents clothed through the
  ADR-15602 fallback chain.
- **Troops zone** (gameplay tier, 800 agents): placed via formation and grid generators, steered by `regia_nav_det` flow
  fields + ORCA avoidance, driven by a fuzzy combat/morale/cover brain with budgeted perception and sound events.
- **Ambient zone** (ambient tier, 10,000 agents): placed via area+density and spline generators around the perimeter and
  stands, seamlessly spanning GPU clip-texture meshes (`T2`) and animated octahedral impostors (`T3`) with terrain
  slope adaptation.
- Headless verification mode (`--headless --steps 300 --verify-determinism`) runs two passes (1-thread vs 8-thread,
  different viewer positions, different ambient budgets) and prints `sim_digest`, per-tier counts, and timings.

---

## 10. Build changes, acceptance criteria, numeric bars, and owed platform legs

All ten build changes of ADR-15606 are staged under `queue/staged/v096-crowds` and execute behind v0.9.1–v0.9.5 priority
on shared hosts. No CI unit test may assert wall-clock elapsed time (`elapsed() < X`); hardware performance bars are
verified in dedicated `#[ignore]` bench / acceptance runs recorded in work reports.

### 10.1 Lane overview and READY lines

| Lane | Crate(s) / scope | Depends on | READY line |
|---|---|---|---|
| `v096-crowd-spec` | Spec 146, `docs/formats/crowds.md`, Spec 85 § 9, Spec 12 § 4a, `proposed-formats.ron`, ADR-15611, planned provenance | none | `CROWDSPEC READY <head40>` |
| `v096-crowd-brain` | `regia_ai::crowd_brain` (SoA runtime, fuzzy compiler/evaluator, explain, digest) | `v096-crowd-spec` | `CROWDBRAIN READY <head40>` |
| `v096-crowd-perception` | `regia_ai::crowd_perception` (spatial hash, neighbors, sight cone + budgeted occlusion, sound) | `v096-crowd-spec` | `CROWDPERC READY <head40>` |
| `v096-crowd-motion-tree` | `regia_animation::crowd_motion` + `crowd.rs` (actions, transitions/sync, additives, pose sharing, slope/pelvis) | `v096-crowd-spec` | `CROWDMOTION READY <head40>` |
| `v096-crowd-placement` | `regia_framework::crowd_placement`, `regia_procgen::nodes::spawn` (`spawn.crowd`), `regia_editor::crowd_place` | `v096-crowd-spec` | `CROWDPLACE READY <head40>` |
| `v096-crowd-gpu-anim` | `regia_render::crowd_gpu` + `crowd_pose_eval.wgsl` + skinned instancing hook + downlevel fallback | `v096-crowd-spec` | `CROWDGPUANIM READY <head40>` |
| `v096-crowd-impostors` | `regia_asset_pipeline::crowd_impostor`, `regia_render::crowd_impostor` + `crowd_impostor{_cull,}.wgsl` | `v096-crowd-spec`, `v096-crowd-gpu-anim` | `CROWDIMPOSTOR READY <head40>` |
| `v096-crowd-formats` | `.crowdbrain.ron`, `.motiontree.ron`, `.crowdplace.ron`, `.crowdbake.bin` loaders/writers, batch 4 freeze, corpus, fuzz | `v096-crowd-spec` | `CROWDFMT READY <head40>` |
| `v096-crowd-integration` | Steering, promotion+brain handoff, net tiers, ADR-15602 cloth chain, `crowd.*` agent methods, book, editor panel, `crowd_showcase` | brain, perception, motion-tree, placement, gpu-anim, impostors, formats, `v096-cloth-character-integration` | `CROWDINT READY <head40>` |
| `v096-crowd-platform-proof` | Vulkan, DX12, Metal, GL, Android Mali/Adreno, Steam Deck counts & perf numbers; iOS checked on Mac | `v096-crowd-integration` | `CROWDPROOF READY <head40>` |
| `v096-crowd-integ` | Roll-up merge, full preflight, feature matrix, perf budgets, doctests, gate green | all above | `CROWDGATE READY <head40>` |

### 10.2 Per-lane testable acceptance criteria

#### Lane 1: `v096-crowd-brain` (`CROWDBRAIN READY <head40>`)
- **Functional**:
  - Compiles and evaluates all 6 membership functions (`Triangular`, `Trapezoid`, `RampUp`, `RampDown`, `Gaussian`,
    `Constant`), all rule operators (`Not`, `AndMin`, `AndProd`, `OrMax`, `OrProbSum`), `SugenoWeightedAverage`,
    `MamdaniCentroid16`, `WinnerTakeAll` with `commitment_bonus`, and `Assign`/`RatePerSecond` feedback registers.
  - Non-finite inputs sanitize to `0.0` without NaN propagation and increment `non_finite_sanitized`.
  - `explain()` matches `step()` outputs bit for bit.
  - `CrowdBrainSnapshot` round-trips to/from `Blackboard` keys identically.
- **Determinism**:
  - 10,000 agents × 100 steps: identical `CrowdBrainBank::digest()` across `chunk = 0` (serial), `chunk = 1`,
    `chunk = 64` on 1, 4, and 8 threads, and across `det_exp` scalar test vectors.
- **Numeric bar** (`#[ignore]` release single-core bench recorded in work report):
  - **≥ 10,000 agents/ms** on one desktop core (≤ 1.0 ms/step for 10,000 agents, 12 inputs, 36 terms, 24 rules, 6 outputs).
  - Zero heap allocations per step after initialization (verified by allocation counter test).
- **Owed platform legs**: Linux x86_64 (`cargo test`, clippy, rustdoc), Android `aarch64-linux-android` (`cargo ndk check`),
  Windows `x86_64-pc-windows-msvc` / `-gnu` check; macOS `aarch64-apple-darwin` check owed to Mac pass.

#### Lane 2: `v096-crowd-perception` (`CROWDPERC READY <head40>`)
- **Functional**:
  - `CrowdSpatialHash` finds the exact same top-8 nearest neighbors as an O(N²) brute-force reference oracle on 1,000
    seeded agents (including negative coordinates, cell boundaries, and co-located agents).
  - Sight cone respects `SightRanges` acquire/lose hysteresis (`sight_holds`) and `Attitudes` team matrix.
  - Both occlusion backends tested: `NavGrid::los` (deterministic grid) and `PhysicsWorld` raycast (with wall blocker);
    budget cap `max_occlusion_checks_per_step` is never exceeded and round-robin cursor visits every needy agent without
    starvation or skipping.
  - ECS `Perceivable` entities appear as sight targets for crowd agents; `HearingEvent` and `CrowdSoundEvent` propagate
    by radius and decay over steps.
  - Ambient agents are strictly excluded from gameplay perception queries.
- **Determinism**:
  - Bit-identical `CrowdPerceptionOutput` digest across thread counts (1 vs 8) and chunk sizes (0 vs 64), and across
    different agent insertion-then-sort orders.
- **Numeric bar** (`#[ignore]` release single-core bench):
  - **≤ 1.5 ms** for 10,000 agents (spatial hash build + neighbor density + sight cone + 256 `NavGrid::los` occlusion
    checks + 16 sound events) on one desktop core. Zero heap allocations per step after warmup.
- **Owed platform legs**: Linux, Android `cargo ndk check`, Windows check; macOS owed to Mac pass.

#### Lane 3: `v096-crowd-motion-tree` (`CROWDMOTION READY <head40>`)
- **Functional**:
  - Archetype without a motion tree produces the exact bit-identical `CrowdAnimator::digest()` of Spec 85 § 3 (regression
    pin).
  - Action states (`idle` variants, `sit`, `talk`, `cheer`, `fire`), looping vs one-shot `Hold`/`TransitionTo`,
    `Linear`/`Smoothstep` cross-fades, and `Marker` sync transitions align foot-plant phases within 0.02 cycle.
  - Up to 4 simultaneous additive layers compose correctly on tier 0; masked upper-body override leaves lower-body legs
    unchanged.
  - Pose sharing remains active: on 500 mixed-action agents in tiers 1–2, `evaluated_poses <= 0.30 * updated` (≥ 70%
    share hit rate).
  - Terrain adaptation: on a 15° ramp, `slope_pitch` converges to `15° ± 0.5°` (clamped at `max_slope_lean_deg`),
    `pelvis_drop > 0` on all tiers (0, 1, 2), and tier-0 planted feet track the ramp height with skate ≤ 0.10 m/s.
- **Determinism**:
  - Bit-identical motion-tree sim digest across chunk sizes (0, 1, 32) and thread counts (1, 8); viewer position changes
    do not alter motion-tree sim digest.
- **Numeric bar** (`#[ignore]` release single-core bench):
  - **≤ 2.5 ms** for 1,000 CPU agents (60 joints, tiers 0–1 with pose sharing on, actions + 1 additive + slope/pelvis)
    on one desktop core.
- **Owed platform legs**: Linux, Android `cargo ndk check`, Windows check; macOS owed to Mac pass.

#### Lane 4: `v096-crowd-placement` (`CROWDPLACE READY <head40>`)
- **Functional**:
  - All 4 generators (`Area` with polygon + density map + Bridson Poisson/JitteredGrid, `Spline` curve/band, `Grid`,
    `Formation` from `.formation.ron` and `FormationShape`) and explicit `Locators` (`CrowdLocator` component) produce
    valid, ground-snapped, spacing-respecting spawn records.
  - `spawn.crowd` procgen node registers in `regia_procgen`, passes pin/setting validation, filters `density > 0`, and
    emits deterministic `CrowdSpawnSet`.
  - Editor placement tool creates/edits generators and locators with `UndoStack` undo/redo, live gizmo preview, and
    `editor.crowd_place_*` parity.
  - Gameplay IDs occupy `0..n_gp` and ambient IDs occupy `AMBIENT_ID_BIT | 0..n_amb`; adding/removing ambient generators
    never shifts gameplay IDs.
- **Determinism**:
  - Same `.crowdplace.ron` + seed produces bit-identical `Vec<CrowdSpawnRecord>` across repeated runs and platforms;
    editing generator `k + 1` leaves records of generators `0..=k` bit-identical.
- **Numeric bar**: Placing 10,000 points across area + density + spacing hash completes in ≤ 50 ms on one desktop core
  (`#[ignore]` bench).
- **Owed platform legs**: Linux, Android `cargo ndk check` (runtime crate; editor tool is desktop-only), Windows check;
  macOS owed to Mac pass.

#### Lane 5: `v096-crowd-gpu-anim` (`CROWDGPUANIM READY <head40>`)
- **Functional**:
  - Cooks an archetype's clips into a `Mat3x4` clip texture (`RGBA16F` and `RGBA32F` paths); `crowd_pose_eval.wgsl`
    compiles cleanly through Naga/wgpu on Vulkan (lavapipe + RTX 5080), DX12, Metal, and GLES.
  - **CPU vs GPU pose parity**: GPU compute output `JointMatrix` readback matches CPU `CrowdAnimator` evaluation on the
    same clip/phase/blend/additive/slope parameters within `≤ 1e-3` max matrix element error (`RGBA32F`) / `≤ 5e-3`
    (`RGBA16F`).
  - Integrates with `regia_render::frame::skinned_instancing`: 2,000 GPU-animated agents of 1 archetype draw in **1
    indirect draw call** in the forward color pass (`DrawStats::skinned_instanced`).
  - Downlevel fallback test: simulated `!COMPUTE_SHADERS` falls back to CPU pose-shared palettes without panic and sets
    `CrowdGpuStats::fallback_reason`.
- **Numeric bar**:
  - **2,000 visible GPU-animated mesh agents (60 joints, LOD1)** evaluate in **≤ 0.8 ms** GPU compute on RTX 5080 and
    **≤ 1.8 ms** on Steam Deck (measured in `v096-crowd-platform-proof` or 5080 card test).
- **Owed platform legs**: Lavapipe shader/readback tests in lane; RTX 5080 card run; Windows DX12/Vulkan, Android Mali,
  Steam Deck, macOS Metal, and iOS Simulator checked in `v096-crowd-platform-proof` (Android `cargo ndk check` in lane).

#### Lane 6: `v096-crowd-impostors` (`CROWDIMPOSTOR READY <head40>`)
- **Functional**:
  - Deterministic CPU baker produces bit-identical albedo+coverage, normal+depth, and tint-mask atlases across runs for
    `grid ∈ {6, 8}`, `cell ∈ {32, 64}`, multi-frame clips, with shared bounding sphere across all poses.
  - BC7 (desktop) and ASTC 6×6 (mobile) compression plus RGBA8 fallback round-trip cleanly.
  - `crowd_impostor_cull.wgsl` + `crowd_impostor.wgsl` compile through Naga/wgpu, cull frustum/distance/budget into 1
    indirect draw per archetype, blend 3 hemi-octahedral views + temporal phase frames, apply team tint mask, and
    cross-fade with complementary dither against `T2` GPU clip-texture meshes.
- **Pop metric bar** (automated lavapipe/GPU oracle test):
  - Silhouette IoU **≥ 0.85** between `T2` mesh and `T3` impostor across the transition band.
  - Cropped mean linear luminance delta **ΔL ≤ 0.06**.
  - Max per-meter RMS pixel delta across 10 steps through the fade band **≤ 0.03**.
- **VRAM bar**:
  - Cooked `.crowdbake.bin` VRAM footprint **≤ 24 MiB/archetype** (desktop preset) and **≤ 8 MiB/archetype** (Deck/mobile
    preset).
- **Owed platform legs**: Lavapipe bake + pop-metric test in lane; RTX 5080 card run; Android `cargo ndk check`;
  Windows, Deck, Mali, macOS, iOS in `v096-crowd-platform-proof`.

#### Lane 7: `v096-crowd-formats` (`CROWDFMT READY <head40>`)
- **Functional**:
  - Implements loaders, validators, and canonical writers for all 5 v1 batch-4 formats specified in
    [docs/formats/crowds.md](../formats/crowds.md): `.crowdbrain.ron` (`crowd-brain`), `.motiontree.ron`
    (`crowd-motion-tree`), `.crowdplace.ron` (`crowd-place`), `.crowdbake.bin` (`crowd-bake`) and
    `.crowdarchetype.ron` (`crowd-archetype`).
  - Peeks `format_version` before typed RON parse; refuses unknown versions and unknown fields (`#[serde(deny_unknown_fields)]`)
    with the exact lowercase error codes.
  - `.crowdbake.bin` validates `RCBK` magic, v1 version, bounds before every allocation, finite floats, valid indices,
    and zero trailing bytes.
  - Canonical RON round-trip (`write -> parse -> write` byte-identical) for all 4 RON formats.
  - Registers all 5 formats in `format-hashes.ron`, `regia upgrade-project` (v1 recognized and preserved byte-for-byte,
    unknown version refused), corpus fixtures
    (`crates/regia_agent/tests/fixtures/format-corpus/crowd-{brain,motion-tree,place,bake,archetype}/v1.*`), and
    5 fuzz targets (`crowd-brain`, `crowd-motion-tree`, `crowd-place`, `crowd-bake`, `crowd-archetype`).
  - Ships `crowd.validate`, `regia crowd check` and the tool authors' page `book/agents/crowd-files.md`, whose examples a
    test loads.
  - Removes the 4 entries from `docs/formats/proposed-formats.ron` and updates `docs/specs/12-assets.md` § 4a from
    `proposed` to `built` in the same commit.
  - **Zero frozen-format changes**: every batch 1–3 format hash in `format-hashes.ron` is unchanged.
- **Checks**: `cargo xtask check-formats`, `cargo test -p xtask --test specout_format_rows`,
  `cargo test -p regia_cli --bin regia upgrade_project`, `cargo test -p regia_agent --test fuzz_targets`.
- **Deadline**: Completes before format batch 4 freeze (**Sun 2027-01-10**; target ~2026-12-22 per ADR-15606).
- **Owed platform legs**: Linux, Android `cargo ndk check`, Windows check; macOS owed to Mac pass.

#### Lane 8: `v096-crowd-integration` (`CROWDINT READY <head40>`)
- **Functional**:
  - Wires the full `FixedUpdate` pipeline (perception → brain → steering [`NavMesh` / `DetFlowField` / `DirectKinematics`]
    → motion tree → promotion → `CrowdSimDigest`) and `PostUpdate` render tier dispatch (T0/T1/T2/T3).
  - Promotion/demotion preserves `CrowdBrainHandoff` and `CrowdMotionHandoff` into/from `Blackboard` and `Animator`
    without modifying `CrowdHandoff`'s wire layout.
  - Ambient → Gameplay promotion re-initializes deterministically from `(placement_seed, ambient_slot, fixed_step_index)`
    and passes the diverged-client determinism test (§ 2.5 test 5).
  - Clothed crowd agents step cleanly down the ADR-15602 fallback chain (learned GPU cloth → XPBD → skinned → impostor)
    under budget caps and NaN guards.
  - Network tiers: server-authoritative `CrowdAgentLink` + `CrowdNetState` for gameplay, `CrowdAmbientSeed` for ambient;
    lockstep `DesyncHash` includes `CrowdSimDigest` only.
  - Ships all `crowd.*` and `editor.crowd_*` agent methods, `Panel::Crowd` with 100% `agent_parity_scan` green,
    `book/agents/crowd-runtime.md`, `book/user-guide/crowds.md`, `book/SUMMARY.md`, `book/COVERAGE.md`, and
    `samples/crowd_showcase` (crew + troops + 10,000 ambient agents, all Regia-owned assets).
- **Determinism**: Full 6-test determinism matrix (§ 2.5) passes on `samples/crowd_showcase --headless --steps 300`.
- **Owed platform legs**: Linux + lavapipe agent tests, Android `cargo ndk check`, Windows check; multi-GPU/device
  perf numbers run in `v096-crowd-platform-proof`.

#### Lane 9: `v096-crowd-platform-proof` (`CROWDPROOF READY <head40>`)
Runs `samples/crowd_showcase` and the crowd benchmark suite across every target backend and hardware class, recording
real numbers and screenshots in the work report and `docs/perf-log.md`:

| Target / Hardware | Backend | Visible agents bar | Frame rate / GPU crowd pass bar | Verification method |
|---|---|---|---|---|
| **Desktop reference (the test machine RTX 5080)** | Vulkan (Linux) | **≥ 10,000 visible agents** (≤ 16 T0 + ≤ 250 T1 + ≤ 2,000 T2 GPU mesh + ≥ 7,750 T3 impostor) at 1440p High | **≥ 60 fps** (≤ 16.6 ms frame, ≤ 3.5 ms combined GPU crowd passes) | `~/bin/rig-slot.sh --card the test machine`, PCIe Gen5 x8 noted |
| **Windows (a test machine)** | DX12 and Vulkan | **≥ 10,000 visible agents** at 1440p High | **≥ 60 fps** (≤ 4.0 ms GPU crowd passes), DX12 & Vulkan pop metrics pass | `<host>` (40 GB cap, RIG-IN-USE.txt) |
| **Handheld (Steam Deck)** | Vulkan (RADV) | **≥ 3,000 visible agents** (≤ 8 T0 + ≤ 64 T1 + ≤ 500 T2 + ≥ 2,400 T3) at 1280×800 Deck preset | **≥ 60 fps** (≤ 16.6 ms frame, ≤ 4.5 ms GPU crowd passes) | `<host>`, `flock /tmp/regia-deck.lock` |
| **Android Mali (TEST Pixel 9 Pro)** | Vulkan + GLES fallback check | **≥ 1,000 visible agents** at 1080p Mobile preset | **≥ 30 fps** (≥ 500 agents at 60 fps, ≤ 6.0 ms GPU crowd passes); ASTC 6×6 impostors verified | `adb -s adb-TESTPHONE0002L-xsZV5e._adb-tls-connect._tcp` under flock |
| **Android Adreno (Fairphone 5)** | Vulkan + GLES fallback check | **≥ 1,000 visible agents** at 1080p Mobile preset | **≥ 30 fps**; pop metric & zero NaN/device-lost verified | `adb -s adb-testphone-0004._adb-tls-connect._tcp` under flock |
| **macOS Apple Silicon (`the test Mac`)** | Metal (`aarch64-apple-darwin`) | **≥ 5,000 visible agents** at 1440p Medium/High | **≥ 60 fps**, Metal compute pose eval + impostor draw verified | `ssh the test Mac` under fcntl lock, `caffeinate -i` |
| **iOS (`the test Mac` Simulator + device if signed)** | Metal (`aarch64-apple-ios-sim` / `aarch64-apple-ios`) | Compiles + Simulator render smoke (≥ 1,000 agents) | Pop metric & ASTC impostor decode green; device pass recorded if signing identity active | Checked on `the test Mac` (ADR-10926) |
| **OpenGL / Downlevel** | GL / lavapipe no-compute | ≥ 1,000 visible agents on fallback path | Zero panic, `CrowdGpuStats::fallback_reason` populated, clean visual output | Headless lavapipe / GL harness |

- Also verifies cross-platform **gameplay `CrowdSimDigest` equality** between Linux x86_64, Windows x86_64, macOS
  aarch64, and Android aarch64 on `samples/crowd_showcase --headless --steps 300`.
- Any temporarily unavailable hardware leg is explicitly recorded as owed with the exact rerun command (never silently
  skipped).

#### Lane 10: `v096-crowd-integ` (`CROWDGATE READY <head40>`)
- Merges all nine build changes onto the v0.9.6 integration line.
- Runs full `cargo xtask preflight` (with dependents), `cargo xtask check-features`, `cargo xtask check-formats`,
  `cargo xtask check-provenance`, `cargo xtask docs-links`, `cargo xtask adr-index`, `cargo xtask comment-lint`,
  `cargo xtask det-scan`, `cargo xtask perf-budgets --counts-only --enforce`, doctests, `agent_parity_scan`, and all
  cross-cutting coverage tests (`book_cli_coverage`, `upgrade_project`, `shader_sources`, `fuzz_targets`,
  `specout_format_rows`).
- Verifies every numeric bar and platform proof row from `v096-crowd-platform-proof` is green (or explicitly owner-waived
  in an ADR).

---

## 11. Planned provenance rows

Every algorithm in this specification is derived from published literature or Regia's own design — never from
proprietary crowd software code, builds, or assets (ADR-15606 point 3). The corresponding rows are recorded in
`docs/provenance.md` (and updated with final file/test paths as each build change lands):

1. **Fuzzy inference for crowd brains** (`regia_ai::crowd_brain`): Mamdani (1974) & Mamdani & Assilian (1975) fuzzy
   rule-based inference and centroid defuzzification; Takagi & Sugeno (1985) zero-order weighted-average fuzzy
   identification; Zadeh (1965) fuzzy sets and min/max T-/S-norms.
2. **Spatial hashing for crowd perception** (`regia_ai::crowd_perception`): Teschner et al. (VMV 2003) uniform grid
   spatial hashing; Reynolds (GDC 1999) neighborhood steering/perception queries; CSR counting-sort deterministic layout
   (Regia design).
3. **Crowd motion tree, sync markers, and slope/pelvis adaptation** (`regia_animation::crowd_motion`): Kovar, Schreiner
   & Gleicher (SCA 2002) footplant constraints; David Rosen (GDC 2014) procedural pelvis-drop terrain adaptation;
   composition of Regia's `CrowdAnimator`, `Pose`, and `SyncSetup`.
4. **Deterministic Bridson Poisson-disc crowd placement** (`regia_framework::crowd_placement`): Bridson (SIGGRAPH 2007
   Sketches) fast Poisson-disc sampling in arbitrary dimensions; composition of Regia's `regia_procgen` spline/polygon
   and `regia_ai::formation_asset` systems.
5. **GPU bone-matrix clip-texture skinning** (`regia_render::crowd_gpu`): Dudash (NVIDIA 2007) skinned instancing with
   shared bone buffers; Thalmann & Musse (*Crowd Simulation*, 2nd ed., 2013, ch. 7) GPU-evaluated crowd palettes;
   composition with Regia's `JointMatrix` and GPU-driven skinned instancing.
6. **Animated hemi-octahedral crowd impostors** (`regia_asset_pipeline::crowd_impostor`, `regia_render::crowd_impostor`):
   Cigolle et al. (JCGT 2014) hemi-octahedral direction mapping; Castaño (2010) alpha-preserving mipmaps; Schaufler
   (1995) & Millan & Rudomin (2006) impostor-based crowd rendering; extending Regia's `regia_terrain::scatter::impostor`.
