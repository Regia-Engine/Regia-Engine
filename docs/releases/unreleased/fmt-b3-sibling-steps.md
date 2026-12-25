# v0.9: format batch 3 data-shape steps (`material` v9, `spring` v2, `motiondb` v3)

Ships three one-step frozen-format extensions (ADR-15797, ADR-7724 one-step rule against v0.8.1) adding authored data
shape only, ahead of the batch-3 freeze. Runtime and cook behavior changes land in a later release.

## New

- **`.material.ron` v9 (`MATERIAL_FORMAT_VERSION = 9`, `COOKED_MATERIAL_VERSION = 10`, ADR-15797).**
  - `MaterialAssetRon::real_size_mm: Option<[f32; 2]>` stores optional physical UV tile dimensions in millimeters
    (`[width_mm, height_mm]`, finite and strictly positive when present, default `None`).
  - `MaterialAssetRon::card_maps: Option<CardMapSlots>` stores optional baked card-map texture slots
    (`strand_map` for T2 linear RGBA strand data and `flow_map` for T3 linear tangent-space XY flow; T0 color+alpha
    reuses `base.base_color_map` and T1 normal XY reuses `base.normal_map`).
  - `migrate_material_v8_to_v9` migrates v8 files with both fields `None` and refuses mislabelled v8 files carrying v9
    fields. `CookedStandardMaterial::from_postcard` keeps loading cooked v4–v9 payloads without recooking.
  - Added `docs/formats/material-v9.example.ron`, updated `docs/formats/material.ron.schema.json` and the material
    guides, and added corpus fixture `material/v9.ron`.
- **`.spring.ron` v2 (`SPRING_FORMAT_VERSION = 2`, ADR-15797).**
  - `SpringChain::joint_limits: Vec<SpringJointLimit>` stores optional per-joint angle limits in radians
    (`joint`, `cone_half_angle: Option<f32>` in `0..=π`, `twist_min`/`twist_max: Option<f32>` in `-π..=π` with
    `twist_min <= twist_max`; empty by default).
  - `migrate_spring` migrates v1 to v2 (`spring_migration_sources` = `[1]`), wired into `regia upgrade-project`.
  - Updated `docs/formats/spring-ron.md`, fuzz fixture `spring-ron.ron`, and added corpus fixture `spring/v2.ron`.
- **`.motiondb.ron` v3 (`MOTIONDB_FORMAT_VERSION = 3`, ADR-15797).**
  - `EntrySource::custom_features: Vec<CustomFeatureChannel>` stores optional named per-clip custom feature channels
    (`name`, `value: CustomFeatureValue::{Scalar(f32), Vector(Vec<f32>)}`, `weight` defaulting to `1.0` in
    `0..=MAX_GROUP_WEIGHT`, consistent shape per name across entries; empty by default).
  - `motiondb-cooked` stays at version 4 (`COOKED_MOTIONDB_VERSION = 4`); `cook_motiondb` validates v3 sources and
    emits identical cooked v4 payloads.
  - Updated `docs/formats/motiondb-ron.md`, fuzz fixture `motiondb.ron`, and added corpus fixture `motiondb/v3.ron`.

## Changed

- `regia upgrade-project` replaces `unmigrated("spring", ...)` with `migrate_spring` and updates `material` and
  `motiondb` migrations to v9 and v3.
- `crates/regia_cli/tests/format_corpus_upgrade.rs` adds `material`, `spring`, and `motiondb` suffix mappings so the
  bare-`.ron` historical corpus fixtures (`material/v7.ron`, `spring/v1.ron`, `motiondb/v2.ron`) upgrade cleanly.
- Updated `docs/formats/format-hashes.ron`, `docs/specs/12-assets.md` § 4a, and API snapshots for `regia_asset` and
  `regia_animation`.

## Fixed

- None.

## Upgrade

- **`.material.ron` 8 → 9:** v1–v8 files load unchanged with `real_size_mm: None` and `card_maps: None`; run
  `regia upgrade-project --write` to rewrite on-disk materials to v9. Host Rust code constructing `MaterialAssetRon`
  with explicit struct literals without `..` must add `real_size_mm: None, card_maps: None`.
- **`.spring.ron` 1 → 2:** v1 files load unchanged with `joint_limits: Vec::new()`; run
  `regia upgrade-project --write` to rewrite on-disk `.spring.ron` files to v2. Host Rust code constructing
  `SpringChain` with explicit struct literals without `..` must add `joint_limits: Vec::new()`.
- **`.motiondb.ron` 2 → 3:** v1–v2 files load unchanged with `custom_features: Vec::new()`; run
  `regia upgrade-project --write` to rewrite on-disk `.motiondb.ron` files to v3. Host Rust code constructing
  `EntrySource` with explicit struct literals without `..` must add `custom_features: Vec::new()`.

## Known issues

- Runtime consumption of `real_size_mm`, persistent `card_maps` slots, `SpringChain::joint_limits`, and
  `EntrySource::custom_features` is intentionally deferred to a later release.
