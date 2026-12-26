# Motion database custom feature channels

External authoring tools and sibling apps often annotate animation clips with discrete labels, time
ranges, and continuous numeric descriptors (such as locomotion speed, style weights, aim vectors, or
slope grades). `.motiondb.ron` v3 (ADR-15797, ADR-15976) maps those concepts directly onto Regia's
motion-matching database tags, spans, and named custom feature channels, cooking them into the
normalized feature vectors and exposing them at runtime and through the agent protocol.

## Mapping an out-of-process tool's clip metadata

| External tool concept | `.motiondb.ron` v3 field | Runtime effect |
|---|---|---|
| Discrete clip-wide label (`"walk"`, `"combat"`, `"injured"`) | Top-level `tags: [...]` (up to 32) + `entries[i].tags` | Baked into per-frame `u32` tag masks; filtered with `SearchFilter { require, forbid }` (`anim.motion_match_set { filter }`). |
| Time-bounded clip label (`[t0, t1)` sub-range) | `entries[i].spans` with `kind: tag(["..."])` | ORed into the frames inside `[start, end)` seconds. |
| Non-entry intro/outro or forbidden landing region | `entries[i].trim: (start, end)` or `spans` with `pass_through` / `unindexed` | Played through or skipped during search without removing clip frames from neighbor sampling. |
| Preferred or discouraged landing window | `spans` with `kind: landing_bias(b)` (`b` in `[-100, 100]`) | Added to candidate cost as a jump target (negative favors landing there). |
| Continuous scalar clip descriptor (e.g. `speed`, `style`, `slope`) | `entries[i].custom_features: [(name: "speed", value: scalar(v), weight: w)]` | Cooked into the feature vector with the schema's normalization mode; queried by name with a runtime target value and weight. |
| Continuous vector clip descriptor (e.g. `aim_dir`, `body_lean`) | `entries[i].custom_features: [(name: "aim_dir", value: vector([x, y, z]), weight: w)]` | Cooked into the feature vector (`1..=64` finite floats per channel); queried by name with a matching-length vector and runtime weight. |

## Authoring `.motiondb.ron` v3

```ron
(
  format_version: 3,
  skeleton: "characters/hero.skeleton",
  schema: (
    root_joint: "hips",
    feet: ["left_foot", "right_foot"],
    normalization: group_deviation,
  ),
  tags: ["walk", "run", "combat"],
  entries: [
    (
      clip: "anim/walk.clip",
      looping: true,
      tags: ["walk"],
      spans: [
        ( kind: landing_bias(-0.25), range: (0.0, 0.2) ),
        ( kind: tag(["combat"]), range: (0.4, 0.8) ),
      ],
      custom_features: [
        ( name: "speed", value: scalar(1.5), weight: 1.0 ),
        ( name: "aim_dir", value: vector([0.0, 0.0, 1.0]), weight: 0.75 ),
      ],
    ),
    (
      clip: "anim/run.clip",
      looping: true,
      tags: ["run"],
      custom_features: [
        ( name: "speed", value: scalar(4.2), weight: 1.0 ),
        ( name: "aim_dir", value: vector([1.0, 0.0, 0.0]), weight: 0.75 ),
      ],
    ),
  ],
)
```

Validation rules:

- Channel names are non-empty and unique within each clip entry.
- Any channel name shared across entries must keep the same scalar/vector kind and vector length
  (`1..=64` finite floats).
- Build weights are finite and in `0.0..=1000.0` (default `1.0`). When multiple entries declare the
  same channel, its schema build weight comes from the first entry that declares it.
- Entries that omit a channel declared on another entry contribute `0.0` for that channel's raw
  dimensions. Mirrored entries (`mirrored: true`) inherit their source entry's custom channel values.
- Total vector dimensions (built-in groups plus custom channels) must fit within `MAX_DIMENSIONS`
  (192).

## Cooking and normalization

Custom feature channels are appended after every built-in feature group in deterministic sorted
channel-name order and normalized with the schema's `normalization` mode (`group_deviation`,
`per_dimension`, or `none`) over all database frames using `f64` accumulators:

- `group_deviation`: each custom channel uses its own pooled standard deviation across its
  dimensions (identical to per-dimension standard deviation for scalar channels; preserves component
  scale for vector channels).
- `per_dimension`: each dimension divides by its own standard deviation.
- `none`: mean-centered only (`scale = weight`).
- Constant channels (deviation below `1e-6`) divide by `1.0`.

In the cooked `.fckd` payload (`motiondb-cooked` v5, ADR-15976), databases with custom channels carry
a postcard channel-descriptor tail before the trailing 64-bit FNV-1a content hash so
`MotionDatabase::from_cooked_payload` restores channel names, kinds, dimensions, and build weights
from it. Cooked files of versions 1 to 4 stay readable and have no custom channels.

## Runtime search and weight-0 baseline equivalence

At runtime, a query supplies each desired channel's target value and search weight
(`CustomFeatureQuery` on `MotionQuery::custom_features` or `MotionMatcher::custom_features`):

- **Matching build weights**: when every channel's query weight equals its cooked build weight, the
  search runs directly on the cooked k-d tree (`KdTree`, `Auto`, or `BruteForce`).
- **Per-query weights**: when a channel's query weight differs from its build weight (or when some
  channels are omitted), the search evaluates the exact canonical 8-lane distance with per-channel
  scales `query_weight / deviation`, producing results bit-identical to building a database with
  those weights.
- **Weight `0.0` or no channels**: setting a channel's weight to `0.0` (or leaving
  `custom_features` empty) contributes exact `+0.0` to every frame's distance, reproducing the v2
  baseline pick and cost bit for bit.
- **Persistent weight overlays**: `MotionDatabase::with_custom_channel_weights` creates a rescaled
  database overlay for long-lived weight changes without mutating the shared database.

## Agent protocol

Custom channels are visible on the existing motion-matching methods (`book/agents/motion-matching.md`):

1. Inspect the database's cooked channels with `anim.motion_match_database`:

```json
{"method": "anim.motion_match_database", "params": {"entity": 4294967310}}
→ { ..., "custom_channels": [
      { "name": "aim_dir", "kind": "vector", "dims": 3, "start": 27, "weight": 0.75 },
      { "name": "speed", "kind": "scalar", "dims": 1, "start": 30, "weight": 1.0 }
    ] }
```

2. Probe a custom channel query without mutating the matcher using `anim.motion_match`:

```json
{"method": "anim.motion_match", "params": {
  "entity": 4294967310,
  "custom_features": [
    { "name": "speed", "value": 4.2, "weight": 1.0 },
    { "name": "aim_dir", "value": [1.0, 0.0, 0.0], "weight": 0.75 }
  ]
}}
→ { ..., "playback": { ..., "custom_features": { "aim_dir": [0.0, 0.0, 1.0], "speed": 1.5 } },
         "probe": { "best": { "clip_name": "run", ... }, "continuation_cost": ..., "method_used": "brute_force" } }
```

   Passing `weight: 0.0` on every channel in `custom_features` yields the exact v2 baseline probe.
   Passing `candidates: 8` includes `custom_channels: { name: cost }` on each candidate row.

3. Drive the live matcher with `anim.motion_match_set` and clear back to the v2 baseline with
   `custom_features: null`:

```json
{"method": "anim.motion_match_set", "params": {
  "entity": 4294967310,
  "custom_features": [ { "name": "speed", "value": 4.2, "weight": 1.0 } ],
  "search": "now"
}}
```

Errors on unknown channel names, duplicate names, scalar/vector mismatches, wrong vector lengths,
non-finite values, or weights outside `0..=1000` return `F0002` with bracketed code
`[bad_custom_feature]` and leave matcher state unchanged.
