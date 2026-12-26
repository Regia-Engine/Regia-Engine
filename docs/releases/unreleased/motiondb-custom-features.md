# v0.9: motion-matching custom feature channels

Cooks `.motiondb.ron` v3 named scalar and vector custom feature channels into normalized motion-matching search
features, supports runtime per-channel query values and weights with exact weight-0 v2 baseline equivalence, and
exposes channels through `regia_agent` (ADR-15976).

## New

- **Custom feature channel cooking and normalization (`regia_animation::motion_matching`, ADR-15976).**
  - Added `CustomChannelSchema` and `FeatureSchema::custom_channels` (`base_dimensions`, `custom_feature_dims`,
    `custom_channel_range`, `custom_channel_by_name`). `MotionDatabaseSource::resolve_schema` and `build` collect
    unique per-clip `custom_features` in deterministic sorted name order, default missing clip entries to `0.0`,
    propagate values to mirrored entries, and normalize each channel with the schema's `NormalizationMode`
    (`GroupDeviation`, `PerDimension`, or `None`) using `f64` accumulators.
  - Added `MotionDatabase::build_entries_with_custom_features`, `frame_custom_feature`,
    `with_custom_channel_weights`, `custom_channel_costs`, and `custom_channel_costs_query`.
- **Per-query custom channel values and weights (`regia_animation::motion_matching`).**
  - Added `CustomFeatureQuery`, `MotionQuery::custom_features`, `MotionMatcher::custom_features`,
    `MotionMatcher::custom_channel_costs`, and query-weight search entry points
    `MotionDatabase::{search_query_filtered, search_query_detailed, search_top_k_query, cost_query}` (plus updated
    `search_query`).
  - Matching build weights execute directly on the cooked k-d tree; dynamic query weights evaluate the exact canonical
    8-lane distance; weight `0.0` (or no custom channels) reproduces the v2 baseline frame and cost bit for bit.
- **`motiondb-cooked` v5: channel descriptors (ADR-15976, ADR-16752).**
  - Databases with custom channels store a postcard-encoded channel descriptor list before the trailing 8-byte FNV-1a
    hash. A database without custom channels differs from its v4 payload only in the version and the hash. All v1–v4
    cooked payloads still load.
- **Agent protocol surface (`regia_agent`).**
  - `anim.motion_match_database` returns `custom_channels`.
  - `anim.motion_match` reports `database.custom_channels`, `playback.custom_features`, active `custom_features`, and
    `candidates[].custom_channels`, and accepts `custom_features` on probe calls.
  - `anim.motion_match_set` accepts `custom_features` (`null` or `[]` clears back to the v2 baseline). Invalid channel
    inputs return `[bad_custom_feature]` without mutating state.
- **Guide page (`book/agents/motiondb-custom-features.md`).** Documents how an out-of-process tool maps clip tags,
  time ranges, and scalar/vector features onto `.motiondb.ron` v3 tags, spans, and custom channels.

## Changed

- `cook_motiondb` now bakes `.motiondb.ron` v3 `custom_features` into the cooked feature vectors and the channel list of
  `motiondb-cooked` v5 instead of dropping them as data-shape-only metadata. Databases without custom channels change
  only in the payload version and its hash, and the importer version makes `regia cook` re-cook cached databases.
- `MotionDatabase::query_from_frame` and `query_with_mean_pose` initialize `custom_features` to empty (effective weight
  `0.0`), while `frame_query` decodes a frame's authored custom channel values and build weights.
- Updated `docs/formats/motiondb-ron.md`, `docs/specs/52-motion-matching.md`, `docs/specs/12-assets.md` § 4a,
  `docs/formats/format-hashes.ron`, `docs/api-snapshots/{regia_animation.txt,BREAKING.md}`, and
  `book/agents/motion-matching.md`.

## Fixed

- None.

## Upgrade

- Host Rust code constructing `FeatureSchema` or `MotionQuery` with explicit struct literals without `..` must add
  `custom_channels: Vec::new()` (on `FeatureSchema`) or `custom_features: Vec::new()` (on `MotionQuery`).
- Host Rust code matching exhaustively on `MotionMatchError` must handle `MotionMatchError::BadCustomFeature(String)`.
- Agent clients that validate results strictly must accept new result keys: `custom_channels` from
  `anim.motion_match_database`; `custom_features` from `anim.motion_match_set`; and `custom_features`,
  `database.custom_channels`, `playback.custom_features` and `candidates[].custom_channels` from
  `anim.motion_match`.
- `.motiondb.ron` v1/v2 files and existing `motiondb-cooked` v1–v4 `.fckd` payloads load as before. The motion database
  importer is now 1.1.0, so `regia cook` cooks cached databases again, once.

## Known issues

- None.
