# Crowd formats: `.crowdbrain.ron`, `.motiontree.ron`, `.crowdplace.ron`, `.crowdbake.bin`, and `.crowdarchetype.ron` (all v1)

Specification: [Spec 146: Crowd agents at runtime](../specs/146-crowd-agents.md) (ADR-15606, ADR-15611, ADR-16641).
Five additive v1 format families for **format batch 4** (frozen Sun 2027-01-10, ADR-10625). No existing frozen
format from batches 1–3 is modified. [Crowd files from a tool](../../book/agents/crowd-files.md) is the page for
programs that write these files.

## 1. Registry summary and shared rules

| Registry name | File extension | Kind | Version | Loader / cooker crate | Corpus fixture | Fuzz target |
|---|---|---|---|---|---|---|
| `crowd-brain` | `.crowdbrain.ron` | `source` | 1 | `regia_ai::crowd_brain` | `crates/regia_agent/tests/fixtures/format-corpus/crowd-brain/v1.crowdbrain.ron` | `crowd-brain` |
| `crowd-motion-tree` | `.motiontree.ron` | `source` | 1 | `regia_animation::crowd_motion` | `crates/regia_agent/tests/fixtures/format-corpus/crowd-motion-tree/v1.motiontree.ron` | `crowd-motion-tree` |
| `crowd-place` | `.crowdplace.ron` | `source` | 1 | `regia_framework::crowd_placement` | `crates/regia_agent/tests/fixtures/format-corpus/crowd-place/v1.crowdplace.ron` | `crowd-place` |
| `crowd-bake` | `.crowdbake.bin` | `cooked` | 1 | `regia_asset::crowd_bake` | `crates/regia_agent/tests/fixtures/format-corpus/crowd-bake/v1.crowdbake.bin` | `crowd-bake` |
| `crowd-archetype` | `.crowdarchetype.ron` | `source` | 1 | `regia_animation::crowd_archetype` | `crates/regia_agent/tests/fixtures/format-corpus/crowd-archetype/v1.crowdarchetype.ron` | `crowd-archetype` |

### Shared RON rules (`.crowdbrain.ron`, `.motiontree.ron`, `.crowdplace.ron`, `.crowdarchetype.ron`)

- `format_version` is peeked before the typed RON parse (`regia_core::version::peek_ron_version`). Any version other
  than `1` is refused with the format's `*_version` error code before the body is deserialized.
- `#[serde(deny_unknown_fields)]` applies at every struct depth; unknown keys return `*_parse`.
- `//` line comments are accepted on read. The writer does not keep them.
- A text is at most 1 MiB (`.crowdplace.ron`: 8 MiB). A larger one is refused with `*_invalid` before it is parsed.
- A name is 1 to 64 UTF-8 bytes. An optional label (a rule's, generator's or locator's `name`) may be empty.
- A file path is project-relative with `/` separators, without `..`, and ends in the suffix of the format it names.
  Whether the file exists is checked by the code that loads it, not by the format.
- `*_invalid` names the refused field, such as `rules[2].when`. A loader stops at the first problem.
- **Canonical writer**: Every source format ships a canonical `to_ron_string(&self)` writer (sorted map keys, fixed
  declaration order, shortest round-trip finite floats) such that `write -> parse -> write` produces identical bytes
  (Spec 23 § 1). The writer validates first, so it does not write a file that its loader refuses.
- **Non-finite floats**: Every `f32` field MUST be finite; `NaN` or `±inf` is refused at validation with `*_invalid`.
- **No migrator in v1**: Version 1 is the first freeze (`*_migration_sources()` returns `Vec::new()`).
  `regia upgrade-project` lists all five extensions, verifies v1 files without modifying bytes, and refuses unknown
  versions. Source `.ron` files ship raw in packages (or alongside cooked assets); `.crowdbake.bin` is derived cooked
  data rebuilt on version or source-hash mismatch.

---

## 2. `.crowdbrain.ron` v1 (`crowd-brain`)

Defines a deterministic fuzzy-logic decision graph compiled into `CompiledCrowdBrain` (`regia_ai::crowd_brain`, Spec
146 § 3).

### 2.1 Schema

```rust
CrowdBrainDef {
    format_version: u32,                     // required, must be 1
    name: String,                            // non-empty, <= 64 UTF-8 bytes
    description: String = "",                // free text, never parsed at runtime
    seed: u64 = 0,                           // base seed mixed with agent_id for tie jitter
    commitment_bonus: f32 = 0.05,            // [0.0, 1.0]; added to current action's score
    min_activation: f32 = 0.01,              // [0.0, 1.0]; below this, discrete output holds
    default_action: String = "locomotion",   // must match a declared action name (or "locomotion")
    default_goal_mode: GoalModeDef = Hold,   // Hold | FollowTarget | FleeTarget | FollowFlowField
                                             // | MoveToGoal | HoldFormation | SeekSmartObject
    vars: [BrainVarDef] = [],                // 0..=16 f32 registers; at most 12 without a reserved name
    inputs: [BrainInputDef],                 // 1..=32 bound channels with linguistic terms
    outputs: [BrainOutputDef],               // 1..=16 continuous or discrete output definitions
    rules: [BrainRuleDef],                   // 1..=128 fuzzy inference rules, declaration order
}

BrainVarDef {
    name: String,                            // unique, non-empty, <= 48 ASCII [a-z0-9_];
                                             // reserved defaults: health_norm(0), stamina_norm(1),
                                             // morale(2), alertness(3) if declared
    default: f32 = 0.0,                      // initial value at spawn, inside min..=max
    min: f32 = 0.0,                          // clamp lower bound
    max: f32 = 1.0,                          // clamp upper bound (> min)
}

BrainInputDef {
    name: String,                            // unique within inputs, non-empty
    channel: String,                         // built-in channel (Spec 146 § 3.2), "var.<name>",
                                             // "action.<name>" or "goal_mode.<Mode>"
    terms: [FuzzyTermDef],                   // 1..=16 linguistic terms per input (total <= 128)
}

FuzzyTermDef {
    name: String,                            // unique within its input, non-empty
    shape: MembershipShape,
}

MembershipShape =
    | Triangular(a: f32, b: f32, c: f32)             // a <= b <= c, a < c
    | Trapezoid(a: f32, b: f32, c: f32, d: f32)      // a <= b <= c <= d, a < d
    | RampUp(a: f32, b: f32)                         // a < b
    | RampDown(a: f32, b: f32)                       // a < b
    | Gaussian(mean: f32, sigma: f32)                // sigma > 0
    | Constant(value: f32)                           // [0.0, 1.0]

BrainOutputDef {
    name: String,                            // unique within outputs
    target: BrainOutputTarget,
    defuzz: DefuzzMethod = SugenoWeightedAverage,    // SugenoWeightedAverage | MamdaniCentroid16 | WinnerTakeAll
    min: f32 = 0.0,                          // continuous outputs only
    max: f32 = 1.0,                          // continuous outputs only (>= min)
    default_value: f32 = 0.0,                // fallback when total firing weight <= 1e-6; inside min..=max
    terms: [FuzzyTermDef] = [],              // 1..=16 with MamdaniCentroid16, empty with the other methods
}

BrainOutputTarget =
    | Action                                 // selects motion-tree state name (WinnerTakeAll)
    | DesiredSpeed                           // continuous m/s [0, 30]
    | HeadingDelta                           // continuous rad/step [-pi, pi]
    | GoalMode                               // selects GoalModeDef (WinnerTakeAll)
    | AdditiveWeight(slot: u8)               // slot 0..=3, continuous [0, 1]
    | VarAssign(var: String)                 // overwrites var.<var>
    | VarRate(var: String)                   // integrates var += val * fixed_step, clamped

BrainRuleDef {
    name: String = "",                       // optional label for Brain Inspector
    weight: f32 = 1.0,                       // [0.0, 10.0]
    when: FuzzyExpr,                         // antecedent expression tree (max depth 16, 256 nodes)
    then: [RuleConsequent],                  // 1..=8 consequents
}

FuzzyExpr =
    | Term(input: String, term: String)
    | Not(Box<FuzzyExpr>)
    | AndMin([FuzzyExpr])                    // >= 2 children
    | AndProd([FuzzyExpr])                   // >= 2 children
    | OrMax([FuzzyExpr])                     // >= 2 children
    | OrProbSum([FuzzyExpr])                 // >= 2 children

RuleConsequent =
    | Scalar(output: String, value: f32)             // for SugenoWeightedAverage
    | Term(output: String, term: String)             // for MamdaniCentroid16
    | Action(action: String)                         // for Action target
    | GoalMode(mode: GoalModeDef)                    // for GoalMode target
```

`action.<name>` is `1.0` while the agent's current action is `<name>` and `0.0` otherwise. `<name>` is `locomotion` or an
action some rule votes for; any other name is `crowd_brain_invalid`. `goal_mode.<Mode>` is the same for the goal mode,
with the mode spelled as in the file (`goal_mode.FleeTarget`). Both read the state at the start of the brain step, before
that step commits to a new action, so a rule can say "leave `fire` when the threat is far" and rule order does not change
the result. `time_in_action` tells how long the current action has run.

### 2.2 Example

```ron
(
    format_version: 1,
    name: "troop-rifleman",
    commitment_bonus: 0.05,
    min_activation: 0.01,
    default_action: "locomotion",
    default_goal_mode: FollowFlowField,
    vars: [
        (name: "health_norm", default: 1.0, min: 0.0, max: 1.0),
        (name: "morale", default: 0.85, min: 0.0, max: 1.0),
        (name: "alertness", default: 0.0, min: 0.0, max: 1.0),
    ],
    inputs: [
        (
            name: "threat",
            channel: "threat_distance",
            terms: [
                (name: "close", shape: RampDown(8.0, 20.0)),
                (name: "mid", shape: Triangular(12.0, 28.0, 45.0)),
                (name: "far", shape: RampUp(35.0, 60.0)),
            ],
        ),
        (
            name: "morale",
            channel: "var.morale",
            terms: [
                (name: "low", shape: RampDown(0.2, 0.45)),
                (name: "steady", shape: RampUp(0.4, 0.7)),
            ],
        ),
        (
            name: "firing",
            channel: "action.fire",
            terms: [(name: "yes", shape: RampUp(0.0, 1.0))],
        ),
    ],
    outputs: [
        (name: "action", target: Action, defuzz: WinnerTakeAll),
        (name: "speed", target: DesiredSpeed, defuzz: SugenoWeightedAverage, min: 0.0, max: 5.5, default_value: 1.6),
        (name: "goal", target: GoalMode, defuzz: WinnerTakeAll),
        (name: "aim", target: AdditiveWeight(0), defuzz: SugenoWeightedAverage, min: 0.0, max: 1.0, default_value: 0.0),
    ],
    rules: [
        (
            name: "advance_steady",
            when: AndMin([Term("threat", "far"), Term("morale", "steady")]),
            then: [Action("locomotion"), Scalar("speed", 2.8), GoalMode(FollowFlowField)],
        ),
        (
            name: "engage_mid",
            when: AndMin([Term("threat", "mid"), Term("morale", "steady")]),
            then: [Action("fire"), Scalar("speed", 0.0), Scalar("aim", 1.0), GoalMode(Hold)],
        ),
        (
            name: "retreat_low_morale",
            when: AndMin([Term("threat", "close"), Term("morale", "low")]),
            then: [Action("locomotion"), Scalar("speed", 5.0), GoalMode(FleeTarget)],
        ),
        (
            name: "cease_fire",
            when: AndMin([Term("firing", "yes"), Term("threat", "far")]),
            then: [Action("locomotion"), Scalar("aim", 0.0)],
        ),
    ],
)
```

### 2.3 Validation and error codes

- `crowd_brain_version`: `format_version != 1`.
- `crowd_brain_parse`: RON syntax error or unknown field.
- `crowd_brain_invalid`: a name outside 1..=64 bytes, duplicate var/input/term/output name, exceeding limits (`> 16`
  vars or `> 12` without a reserved name, `> 32` inputs, `> 16` terms in one input or output, `> 128` input terms
  together, `> 16` outputs, `> 128` rules, `> 8` consequents, expression depth `> 16` or `> 256` nodes), unknown
  channel, `var.<name>`, `action.<name>` or `goal_mode.<Mode>`, a `default_action` that is neither `locomotion` nor
  an action of a rule, invalid membership bounds (`a > b`, no width, `sigma <= 0`), or non-finite float.
- `crowd_brain_invalid`, outputs: `Action` and `GoalMode` need `WinnerTakeAll` and no other target accepts it. `min` and
  `max` stay inside the target's range (`DesiredSpeed` `[0, 30]`, `HeadingDelta` `[-pi, pi]`, `AdditiveWeight` `[0, 1]`).
  Two outputs cannot drive one target; `VarAssign` and `VarRate` on one variable count as the same target.
- `crowd_brain_invalid`, consequents: `Scalar` needs a `SugenoWeightedAverage` output, `Term` a `MamdaniCentroid16`
  output with that term, and `Action` and `GoalMode` a brain with such an output.

---

## 3. `.motiontree.ron` v1 (`crowd-motion-tree`)

Defines states, transitions with sync markers, additive layers, and terrain adaptation parameters compiled onto a
`CrowdArchetype` (`regia_animation::crowd_motion`, Spec 146 § 5).

### 3.1 Schema

```rust
CrowdMotionTreeDef {
    format_version: u32,                     // required, must be 1
    name: String,                            // non-empty, <= 64 UTF-8 bytes
    default_state: String = "locomotion",    // must exist in `states`
    terrain: TerrainAdaptDef = default,
    sync_markers: [ClipSyncMarkersDef] = [], // 0..=64 clips, each clip once
    states: [MotionStateDef],                // 1..=64 states, unique names; state 0 is typically Locomotion
    transitions: [MotionTransitionDef] = [], // 0..=256 transition rules
    additive_layers: [AdditiveLayerDef] = [],// 0..=16 additive/masked layers
}

TerrainAdaptDef {
    enabled: bool = true,
    max_slope_lean_deg: f32 = 20.0,          // [0.0, 45.0]
    counter_lean_scale: f32 = 0.5,           // [0.0, 1.0] spine counter-rotation share
    stance_span_m: f32 = 0.45,               // [0.0, 2.0] foot spread used for pelvis drop
    max_pelvis_drop_m: f32 = 0.25,           // [0.0, 1.0] matches FootIkSettings::max_pelvis_drop
    slope_smooth_hz: f32 = 10.0,             // (0.0, 120.0]
}

ClipSyncMarkersDef {
    clip: String,                            // clip name in archetype bank
    markers: [MotionSyncMarkerDef],          // 1..=64, sorted by `phase` on load and on write
}

MotionSyncMarkerDef {
    name: String,                            // e.g. "left_foot", "right_foot"
    phase: f32,                              // normalized [0.0, 1.0)
}

MotionStateDef {
    name: String,                            // unique, non-empty
    kind: MotionStateKind,
    allow_foot_lock: bool = true,
    ground_pin: GroundPinMode = Inherit,     // Inherit | None
}

MotionStateKind =
    | Locomotion                             // uses CrowdArchetype's speed-sorted CrowdGaits
    | Action(
        variants: [ActionVariantDef],        // 1..=16 clips; weighted seeded pick on entry
        looping: bool = true,
        speed: f32 = 1.0,                    // finite, > 0.0
        on_finish: ActionFinish = Hold,      // Hold | TransitionTo(String)
      )

ActionVariantDef {
    clip: String,                            // clip name in archetype bank
    weight: f32 = 1.0,                       // finite, > 0.0
}

MotionTransitionDef {
    from: TransitionFrom,                    // State(String) | Any
    to: String,                              // target state name
    duration_s: f32 = 0.2,                   // [0.0, 5.0]
    curve: BlendCurveDef = Smoothstep,       // Linear | Smoothstep
    sync: SyncModeDef = None,                // None | NormalizedPhase | Marker(String)
    exit_time: Option<f32> = None,           // optional normalized [0.0, 1.0] earliest exit
}

AdditiveLayerDef {
    name: String,                            // unique, non-empty
    slot: u8,                                // 0..=3 (matches brain AdditiveWeight(slot))
    clip: String,                            // additive or override clip name
    mode: LayerBlendMode = Additive,         // Additive | Override
    reference: AdditiveRef = BindPose,       // BindPose | FrameZero
    looping: bool = true,
    speed: f32 = 1.0,                        // finite, > 0.0
    mask_roots: [String] = [],               // joint names whose subtrees receive weight 1.0
                                             // (empty = full skeleton; at most 256, each once)
}
```

### 3.2 Example

```ron
(
    format_version: 1,
    name: "humanoid-troop-motion",
    default_state: "locomotion",
    terrain: (
        enabled: true,
        max_slope_lean_deg: 20.0,
        counter_lean_scale: 0.5,
        stance_span_m: 0.45,
        max_pelvis_drop_m: 0.25,
        slope_smooth_hz: 10.0,
    ),
    sync_markers: [
        (clip: "walk", markers: [(name: "left_foot", phase: 0.0), (name: "right_foot", phase: 0.5)]),
        (clip: "run", markers: [(name: "left_foot", phase: 0.0), (name: "right_foot", phase: 0.5)]),
    ],
    states: [
        (name: "locomotion", kind: Locomotion, allow_foot_lock: true),
        (
            name: "idle_relaxed",
            kind: Action(
                variants: [(clip: "idle_a", weight: 2.0), (clip: "idle_b", weight: 1.0)],
                looping: true,
                speed: 1.0,
                on_finish: Hold,
            ),
            allow_foot_lock: true,
        ),
        (
            name: "fire",
            kind: Action(
                variants: [(clip: "fire_burst", weight: 1.0)],
                looping: true,
                speed: 1.0,
                on_finish: Hold,
            ),
            allow_foot_lock: true,
        ),
        (
            name: "sit",
            kind: Action(
                variants: [(clip: "sit_loop", weight: 1.0)],
                looping: true,
                speed: 1.0,
                on_finish: Hold,
            ),
            allow_foot_lock: false,
            ground_pin: None,
        ),
    ],
    transitions: [
        (from: State("locomotion"), to: "fire", duration_s: 0.18, curve: Smoothstep, sync: None),
        (from: Any, to: "locomotion", duration_s: 0.22, curve: Smoothstep, sync: Marker("left_foot")),
    ],
    additive_layers: [
        (
            name: "aim_upper",
            slot: 0,
            clip: "aim_offset",
            mode: Additive,
            reference: BindPose,
            looping: true,
            speed: 1.0,
            mask_roots: ["spine"],
        ),
    ],
)
```

### 3.3 Validation and error codes

- `crowd_motion_version`: `format_version != 1`.
- `crowd_motion_parse`: RON syntax error or unknown field.
- `crowd_motion_invalid`: empty `name`, duplicate state/layer name, `default_state` missing, transition naming unknown
  `from`/`to` state, `on_finish: TransitionTo` naming unknown state, empty `variants`, non-positive `weight`/`speed`,
  `slot > 3`, out-of-range terrain or phase parameters, or `> 64` states / `> 256` transitions / `> 16` additive layers.
  Also two transitions with the same `from` and `to`, two markers of one clip at the same phase, a clip with no markers,
  and an empty or repeated `mask_roots` entry.

---

## 4. `.crowdplace.ron` v1 (`crowd-place`)

Defines deterministic crowd generators and authored locators (`regia_framework::crowd_placement`, Spec 146 § 6).

### 4.1 Schema

```rust
CrowdPlacementDef {
    format_version: u32,                     // required, must be 1
    name: String,                            // non-empty, <= 64 UTF-8 bytes
    seed: u64 = 1,                           // root placement seed (shared across network clients)
    default_tier: CrowdTierDef = Ambient,    // Gameplay | Ambient
    snap_to: SnapModeDef = Terrain,          // Terrain | NavMesh | DetGrid | None
    min_spacing_m: f32 = 0.75,               // [0.0, 100.0]
    max_slope_deg: f32 = 35.0,               // [0.0, 89.0]
    min_height_y: Option<f32> = None,
    max_height_y: Option<f32> = None,
    scale_range: (f32, f32) = (0.95, 1.05),  // (lo, hi), 0.1 <= lo <= hi <= 5.0
    sync_phase: bool = false,                // false = seeded random initial phase [0, 1)
    default_brain: Option<String> = None,    // project-relative .crowdbrain.ron path
    default_motion_tree: Option<String> = None, // project-relative .motiontree.ron path
    generators: [CrowdGeneratorDef] = [],    // 0..=256 generators evaluated in order
    locators: [CrowdLocatorDef] = [],        // 0..=4096 authored point locators
}

CrowdGeneratorDef {
    name: String = "",
    enabled: bool = true,
    tier: Option<CrowdTierDef> = None,       // None inherits default_tier
    archetype: ArchetypePickDef,             // Single(String) | Weighted([(String, f32)]) | ByTag(String)
    brain: Option<String> = None,
    motion_tree: Option<String> = None,
    initial_action: Option<String> = None,
    tags: [String] = [],
    kind: GeneratorKindDef,
}

GeneratorKindDef =
    | Area(
        polygon: [(f32, f32)],               // 3..=1024 XZ vertices, simple polygon
        sampling: AreaSamplingDef = BridsonPoisson, // BridsonPoisson
                                             // | JitteredGrid(cell_m: f32, jitter: f32), jitter in [0, 1]
        count: Option<u32> = None,           // target cap, 1..=100_000 (None = fill by density_per_m2)
        density_per_m2: f32 = 0.25,          // > 0.0 and area * density <= 100_000 when count is None
        density_map: Option<DensityMapDef> = None,
        facing: AreaFacingDef = Random,      // Random | FixedYaw(f32) | FacePoint((f32, f32, f32)) | AlignSlopeDownhill
      )
    | Spline(
        source: SplineSourceDef,             // SceneEntity(String) | Inline([SplineControlPointDef]), 2..=4096
        spacing_m: f32 = 2.0,                // > 0.0
        count: Option<u32> = None,           // 1..=100_000
        band_width_m: f32 = 0.0,             // >= 0.0
        lateral_spacing_m: f32 = 1.5,        // > 0.0
        jitter_m: f32 = 0.0,                 // >= 0.0
        start_m: f32 = 0.0,                  // >= 0.0
        end_m: f32 = 0.0,                    // >= 0.0
        facing: SplineFacingDef = AlongTangent, // AlongTangent | OppositeTangent | LeftNormal | RightNormal | Random
      )
    | Grid(
        origin: (f32, f32, f32),
        yaw_deg: f32 = 0.0,
        rows: u32,                           // 1..=1000
        cols: u32,                           // 1..=1000 (rows * cols <= 100_000)
        row_spacing_m: f32 = 1.5,            // > 0.0
        col_spacing_m: f32 = 1.5,            // > 0.0
        position_jitter_m: f32 = 0.0,        // >= 0.0
        yaw_jitter_deg: f32 = 0.0,           // [0.0, 180.0]
        occupancy: f32 = 1.0,                // [0.0, 1.0]
      )
    | Formation(
        anchor: (f32, f32, f32),
        yaw_deg: f32 = 0.0,
        source: FormationSourceDef,          // Asset(String) | Ring(radius: f32, spacing: f32)
                                             // | Line(spacing: f32, row_length: u32) | Wedge(spacing: f32);
                                             // lengths > 0.0, row_length 1..=1024
        member_count: u32,                   // 1..=1024
        role_archetypes: { String: String } = {}, // formation slot role -> archetype override
      )

DensityMapDef {
    texture: String,                         // project-relative grayscale image path
    world_min_xz: Option<(f32, f32)> = None, // None = polygon AABB
    world_max_xz: Option<(f32, f32)> = None, // above world_min_xz; give both or neither
    invert: bool = false,
}

SplineControlPointDef {
    position: (f32, f32, f32),
    tangent_in: Option<(f32, f32, f32)> = None,
    tangent_out: Option<(f32, f32, f32)> = None,
}

CrowdLocatorDef {
    name: String = "",
    position: (f32, f32, f32),
    yaw_deg: f32 = 0.0,
    archetype: String,
    tier: Option<CrowdTierDef> = None,
    brain: Option<String> = None,
    motion_tree: Option<String> = None,
    initial_action: Option<String> = None,
    smart_object_role: Option<String> = None,
    tags: [String] = [],
    ignore_spacing: bool = false,
}
```

`JitteredGrid`, `Ring`, `Line` and `Wedge` are written with their field names: `Ring(radius: 4.0, spacing: 1.5)`,
`JitteredGrid(cell_m: 2.0, jitter: 0.3)`. The positional spelling `Ring(4.0, 1.5)` is refused with
`crowd_place_invalid`, and the message gives the accepted spelling. `Asset`, `FixedYaw`, `FacePoint`, `SceneEntity`,
`Inline`, `Single`, `Weighted` and `ByTag` take one unnamed value. A formation's `source` is the shape itself; there is
no wrapper around the three built-in shapes.

### 4.2 Example

```ron
(
    format_version: 1,
    name: "plaza-crowd",
    seed: 42071,
    default_tier: Ambient,
    snap_to: Terrain,
    min_spacing_m: 0.8,
    max_slope_deg: 30.0,
    default_brain: Some("ai/pedestrian.crowdbrain.ron"),
    default_motion_tree: Some("anim/humanoid.motiontree.ron"),
    generators: [
        (
            name: "troop_platoon",
            tier: Some(Gameplay),
            archetype: Single("trooper"),
            brain: Some("ai/troop.crowdbrain.ron"),
            kind: Formation(
                anchor: (0.0, 0.0, 20.0),
                yaw_deg: 180.0,
                source: Asset("ai/platoon.formation.ron"),
                member_count: 32,
                role_archetypes: { "officer": "troop_officer" },
            ),
        ),
        (
            name: "spectators_west",
            tier: Some(Ambient),
            archetype: Weighted([("civilian_a", 3.0), ("civilian_b", 2.0)]),
            kind: Area(
                polygon: [(-40.0, -20.0), (-10.0, -20.0), (-10.0, 20.0), (-40.0, 20.0)],
                sampling: BridsonPoisson,
                count: Some(1200),
                density_per_m2: 0.5,
                facing: FacePoint((0.0, 0.0, 0.0)),
            ),
        ),
        (
            name: "market",
            archetype: ByTag("civilian"),
            kind: Area(
                polygon: [(10.0, -20.0), (40.0, -20.0), (25.0, 20.0)],
                sampling: JitteredGrid(cell_m: 2.0, jitter: 0.3),
            ),
        ),
        (
            name: "honor_guard",
            archetype: Single("trooper"),
            kind: Formation(anchor: (12.0, 0.0, 0.0), source: Ring(radius: 4.0, spacing: 1.5), member_count: 12),
        ),
        (
            name: "queue",
            archetype: Single("civilian_a"),
            kind: Formation(anchor: (-6.0, 0.0, 4.0), source: Line(spacing: 1.2, row_length: 2), member_count: 18),
        ),
        (
            name: "escort",
            archetype: Single("trooper"),
            kind: Formation(anchor: (0.0, 0.0, -30.0), source: Wedge(spacing: 2.0), member_count: 7),
        ),
    ],
    locators: [
        (
            name: "console_operator_01",
            position: (4.5, 0.0, -2.0),
            yaw_deg: 90.0,
            archetype: "crew_tech",
            tier: Some(Gameplay),
            initial_action: Some("sit"),
            smart_object_role: Some("operate"),
            ignore_spacing: true,
        ),
    ],
)
```

### 4.3 Validation and error codes

- `crowd_place_version`: `format_version != 1`.
- `crowd_place_parse`: RON syntax error, unknown field, or one role twice in `role_archetypes`.
- `crowd_place_invalid`: empty `name`, `> 256` generators, `> 4096` locators, polygon with `< 3` vertices or zero area,
  `rows * cols > 100_000`, `member_count == 0 || > 1024`, empty weighted archetype list or non-positive weight, invalid
  `scale_range` or `min_height_y > max_height_y`, or any non-finite float. Also a polygon whose edges cross or touch,
  that repeats a vertex or turns back on itself (the last vertex joins the first by itself), `> 1024` vertices in one
  polygon or `> 16_384` together, `> 64` weighted archetypes, `> 32` tags on one entry or `> 32` role overrides, and the
  positional spelling of `JitteredGrid`, `Ring`, `Line` or `Wedge`.

---

## 5. `.crowdbake.bin` v1 (`crowd-bake`)

Cooked binary container holding one archetype's GPU **clip textures** (Spec 146 § 7) and **animated hemi-octahedral
impostor atlases** (Spec 146 § 8). Little-endian, fixed layout, zero implicit padding, no trailing bytes allowed.
Every count and byte offset MUST be bounds-checked against the remaining file length before allocating.

### 5.1 Header and table of contents

| Offset / Order | Field | Type | Rule / Meaning |
|---|---|---|---|
| 0 | `magic` | `[u8; 4]` | `b"RCBK"` (refused with `crowd_bake_magic` otherwise) |
| 4 | `version` | `u32` | `1` (refused with `crowd_bake_version` otherwise) |
| 8 | `flags` | `u32` | bit 0: has clip texture; bit 1: has impostor atlas; bit 2: has tint mask atlas; bits 3..31 must be 0 |
| 12 | `source_hash` | `[u8; 32]` | BLAKE3 hash of source skeleton + clip assets + bake settings (for incremental recook) |
| 44 | `archetype_name_len` | `u16` | `1..=64` |
| 46 | `archetype_name` | `[u8; len]` | UTF-8 archetype name |
| next | `joint_count` | `u16` | `1..=256` (`MAX_JOINTS_PER_SKIN`) |
| next | `hips_joint` | `u16` | `0..joint_count` or `0xFFFF` (none) |
| next | `clip_count` | `u16` | `1..=64` |
| next | `bound_center_y` | `f32` | Shared bounding-sphere center Y over all baked poses (finite) |
| next | `bound_radius` | `f32` | Shared bounding-sphere radius (finite, `> 0.0`) |
| next | `clip_tex_format` | `u8` | `0 = None`, `1 = Rgba16Float`, `2 = Rgba32Float` |
| next | `clip_tex_width` | `u32` | `joint_count * 3` when `flags & 1 != 0`, else `0` |
| next | `clip_tex_height` | `u32` | Sum of `clip_entries[i].clip_tex_frames` (`<= 4096`) |
| next | `clip_tex_bytes` | `u32` | Exact byte length of `clip_tex_data` (`width * height * bytes_per_texel`) |
| next | `imp_grid` | `u8` | Hemi-octahedral grid side `G ∈ 2..=16` (or `0` when `flags & 2 == 0`) |
| next | `imp_cell` | `u16` | Pixels per view cell `C ∈ {16, 32, 64, 128}` (power of two) |
| next | `imp_mip_count` | `u8` | Mip levels per layer (`1..=8`) |
| next | `imp_total_layers` | `u16` | Sum of `clip_entries[i].impostor_frames` (`<= 64`) |
| next | `imp_compression` | `u8` | `0 = Rgba8`, `1 = Bc7`, `2 = Astc6x6` |
| next | `imp_albedo_bytes` | `u32` | Exact byte length of `imp_albedo_data` (all layers × all mips, layer-major) |
| next | `imp_normal_depth_bytes` | `u32` | Exact byte length of `imp_normal_depth_data` (all layers × all mips, layer-major) |
| next | `imp_tint_mask_bytes` | `u32` | Exact byte length of `imp_tint_mask_data` (`0` when `flags & 4 == 0`; `R8`/`BC4` per layer × mip) |

### 5.2 Per-clip directory (`clip_count` × `CrowdBakeClipEntry`)

| Field | Type | Meaning |
|---|---|---|
| `name_len` | `u16` | `1..=64` |
| `name` | `[u8; name_len]` | UTF-8 clip name (unique within file) |
| `duration_s` | `f32` | Finite, `> 0.0` |
| `ground_speed` | `f32` | Finite, `>= 0.0` (measured gait speed, m/s) |
| `is_additive` | `u8` | `0` = full skinning `Mat3x4`, `1` = additive delta `Mat3x4` |
| `looping` | `u8` | `0` or `1` |
| `clip_tex_row_offset` | `u32` | Starting row in clip texture (`offset + frames <= clip_tex_height`) |
| `clip_tex_frames` | `u32` | Number of baked rows for this clip (`>= 1` when `flags & 1 != 0`) |
| `impostor_layer_offset` | `u16` | Starting layer in impostor `texture_2d_array` (`offset + frames <= imp_total_layers`) |
| `impostor_frames` | `u16` | Number of baked impostor pose layers (`0` if clip has no impostor frames; falls back to clip 0) |

### 5.3 Payload blobs (in exact order, zero trailing bytes)

1. **`clip_tex_data`** (`[u8; clip_tex_bytes]`): Row-major rows `0..clip_tex_height`, each row holding `joint_count`
   packed `Mat3x4` matrices (3 texels per joint: row 0 `[m00, m01, m02, m03]`, row 1 `[m10..m13]`, row 2 `[m20..m23]`),
   stored as IEEE-754 `f16` (`Rgba16Float`, 8 B/texel) or `f32` (`Rgba32Float`, 16 B/texel).
2. **`imp_albedo_data`** (`[u8; imp_albedo_bytes]`): Layer `0..imp_total_layers`, for each layer mip `0..imp_mip_count`
   of side `(imp_grid * imp_cell) >> mip` (block-aligned for BC7 4×4 or ASTC 6×6).
3. **`imp_normal_depth_data`** (`[u8; imp_normal_depth_bytes]`): Same layer-major, mip-major layout as albedo.
4. **`imp_tint_mask_data`** (`[u8; imp_tint_mask_bytes]`): Optional (`flags & 4 != 0`), same layer-major, mip-major
   layout (`R8_UNORM` for `Rgba8`, `BC4_UNORM` for `Bc7`, `R8_UNORM` for `Astc6x6`).

### 5.4 Validation and error codes

- `crowd_bake_magic`: first 4 bytes are not `b"RCBK"`.
- `crowd_bake_version`: `version != 1`.
- `crowd_bake_invalid`: reserved flag bits set, invalid UTF-8 or empty/duplicate clip names, zero or out-of-range
  `joint_count`/`clip_count`/`imp_grid`/`imp_cell`/`imp_mip_count`, non-finite `bound_center_y`/`bound_radius`/
  `duration_s`/`ground_speed`, row/layer range overflow, byte-length mismatch against expected uncompressed/BC7/ASTC
  mip sizes, truncated file, or non-zero trailing bytes.
- `crowd_bake_invalid`, one encoding per value: row and layer offsets continue the clip before them, starting at 0;
  `clip_tex_frames` is 0 without a clip texture; every `imp_*` field and every `impostor_frames` is 0 without an atlas; a
  tint mask needs an atlas; clip 0 has at least one impostor layer when there is an atlas; and no mip has side 0. A file
  that decodes therefore encodes to the same bytes.

---

## 6. `.crowdarchetype.ron` v1 (`crowd-archetype`)

The authored input of one crowd archetype (`regia_animation::crowd_archetype`, Spec 146 § 5.7): the skeleton, its
level-of-detail meshes, its clips and gaits, and the bake settings. A cook builds a `CrowdArchetype` from it and writes
the `.crowdbake.bin` of § 5.

### 6.1 Schema

```rust
CrowdArchetypeDef {
    format_version: u32,                     // required, must be 1
    name: String,                            // the name a .crowdplace.ron uses
    skeleton: String,                        // project-relative skinned mesh or skeleton asset
    meshes: [ArchetypeMeshDef],              // 1..=8 levels of detail, the most detailed first
    clips: [ArchetypeClipDef],               // 1..=64, unique names
    gaits: [ArchetypeGaitDef],               // 1..=64, each clip once
    sync_markers: [ClipSyncMarkersDef] = [], // as in § 3.1; empty takes the motion tree's
    motion_tree: Option<String> = None,      // project-relative .motiontree.ron path
    brain: Option<String> = None,            // project-relative .crowdbrain.ron path
    tint_mask: Option<String> = None,        // project-relative image path
    bake: ArchetypeBakeDef = default,
    tags: [String] = [],                     // 0..=32, each once; ArchetypePickDef::ByTag selects by them
}

ArchetypeMeshDef {
    mesh: String,                            // project-relative mesh asset
    screen_size: f32,                        // [0.0, 1.0], lower than the entry before it
}

ArchetypeClipDef {
    name: String,                            // the name motion trees, gaits and markers use
    source: ClipSourceDef,
    loop: bool = true,
    additive: bool = false,
    impostor_frames: Option<u16> = None,     // poses in the impostor atlas; None lets the bake choose
}

ClipSourceDef {
    path: String,                            // project-relative animation asset
    take: Option<String> = None,             // None takes the only one in the file
}

ArchetypeGaitDef {
    clip: String,                            // a clip of this file that is not additive
    speed_mps: GaitSpeedDef = Auto,          // Auto | Fixed(f32), >= 0.0
}

ArchetypeBakeDef {
    clip_tex_format: ClipTexFormatDef = Rgba16Float, // Rgba16Float | Rgba32Float
    impostor: bool = true,
    impostor_views: u8 = 8,                  // 2..=16, the grid side `imp_grid` of § 5.1
}
```

`Auto` measures a gait's speed from the clip's root motion. The cook refuses `Auto` for a clip without root motion, which
only it can see; the format check cannot.

### 6.2 Example

```ron
(
    format_version: 1,
    name: "trooper",
    skeleton: "chars/trooper.glb",
    meshes: [
        (mesh: "chars/trooper.glb", screen_size: 0.35),
        (mesh: "chars/trooper_lod1.glb", screen_size: 0.12),
        (mesh: "chars/trooper_lod2.glb", screen_size: 0.0),
    ],
    clips: [
        (name: "idle_a", source: (path: "anim/idle.glb"), impostor_frames: Some(2)),
        (name: "walk", source: (path: "anim/moves.glb", take: Some("walk")), impostor_frames: Some(8)),
        (name: "run", source: (path: "anim/moves.glb", take: Some("run")), impostor_frames: Some(8)),
        (name: "fire_burst", source: (path: "anim/fire.glb"), loop: false),
        (name: "aim_offset", source: (path: "anim/aim.glb"), additive: true),
    ],
    gaits: [
        (clip: "idle_a", speed_mps: Fixed(0.0)),
        (clip: "walk"),
        (clip: "run"),
    ],
    sync_markers: [
        (clip: "walk", markers: [(name: "left_foot", phase: 0.0), (name: "right_foot", phase: 0.5)]),
        (clip: "run", markers: [(name: "left_foot", phase: 0.0), (name: "right_foot", phase: 0.5)]),
    ],
    motion_tree: Some("anim/humanoid.motiontree.ron"),
    brain: Some("ai/troop.crowdbrain.ron"),
    bake: (clip_tex_format: Rgba16Float, impostor: true, impostor_views: 8),
    tags: ["troop"],
)
```

### 6.3 Validation and error codes

- `crowd_archetype_version`: `format_version != 1`.
- `crowd_archetype_parse`: RON syntax error or unknown field.
- `crowd_archetype_invalid`: a name outside 1..=64 bytes, a path that is not project-relative, `meshes` outside 1..=8,
  `clips` or `gaits` outside 1..=64, `screen_size` outside `[0, 1]` or not lower than the entry before it, duplicate clip
  name, a gait or marker list naming an unknown clip, a gait naming an additive clip or a clip of another gait, a
  negative `Fixed` speed, `impostor_frames` adding up to more than 64, `impostor_views` outside 2..=16, marker errors as
  in § 3.3, `> 32` or duplicate tags, or any non-finite float.
