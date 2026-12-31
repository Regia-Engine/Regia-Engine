# `<name>.corridor.ron`: spline cut-and-fill corridor profile (v1)

Code: `regia_terrain::corridor`. Spec: `docs/specs/82-terrain-editing.md` § 16. Decision: ADR-16089.

A corridor profile defines the cross-section and vertical-grading rules for carving roads, rail
beds, canals, levees and ramps into a terrain along a `Spline` entity.

```ron
(
    format_version: 1,
    bed_half_width_left_m: 4.0,
    bed_half_width_right_m: 4.0,
    cross_fall_pct: 2.0,
    superelevation: Some((
        factor_m: 40.0,
        max_pct: 8.0,
    )),
    ditch: Some((
        width_m: 1.5,
        depth_m: 0.5,
    )),
    cut_slope_hv: 1.5,
    fill_slope_hv: 2.0,
    max_cut_m: 30.0,
    max_fill_m: 30.0,
    cut_bench: Some((
        interval_m: 8.0,
        width_m: 2.0,
    )),
    catch_rounding_m: 1.0,
    vertical: (
        mode: FollowGround,
        max_grade_pct: 8.0,
        vertical_curve_k_m: 15.0,
        elevation_offset_m: 0.0,
        smooth_window_m: 0.0,
        vpi_tolerance_m: 0.05,
    ),
    sample_spacing_m: 1.0,
    source_road: Some((
        road_asset: "roads/highway.road.ron",
        road_name: Some("MainRoad"),
        station_range_m: Some((0.0, 120.0)),
        extra_width_m: 0.5,
        sync_cross_section: true,
    )),
)
```

## Rules

- `format_version` is required and is checked before the typed parse. Version `0` or any version
  above `1` is refused with an error naming the version.
- Unknown fields are refused (`deny_unknown_fields`). Files larger than 1 MiB are refused before
  parsing.
- Omitted fields take the defaults of `CorridorProfile::default()`: symmetric 4.0 m bed half-widths,
  2.0% outward crown, no superelevation, no ditch, 1.5:1 cut slope, 2.0:1 fill slope, 30.0 m max
  cut and fill, no cut bench, 0.0 m catch rounding, `FollowGround` vertical profile with 8.0% max
  grade, `K = 15.0` m/% vertical curves, 0.0 m elevation offset, 0.0 m smoothing window, 0.05 m
  VPI tolerance, 1.0 m station sample spacing, and `source_road: None`.
- `source_road` (optional, omitted when `None`; ADR-16096) links this corridor to a frozen
  `.road.ron` v1 asset without altering `.road.ron`:
  - `road_asset`: non-empty project-relative path (no leading `/`, no `..`, max 512 bytes).
  - `road_name`: optional non-empty scene entity `Name` filter (`None` matches all `RoadOf` splines
    pointing at `road_asset`).
  - `station_range_m`: optional `(start_m, end_m)` horizontal station slice (`0.0 <= start_m <
    end_m <= 1_000_000.0`, finite).
  - `extra_width_m`: extra width added to each bed half-width beyond carriageway + shoulder
    (`0.0..=500.0`, finite, default `0.0`).
  - `sync_cross_section`: derive `bed_half_width_left_m`, `bed_half_width_right_m`, and
    `cross_fall_pct` from the linked `.road.ron` asset (default `true`).
- `vertical.mode` is `FollowGround` or `SplineY`.
- Numeric bounds:
  - `bed_half_width_left_m`, `bed_half_width_right_m`: `0.0..=1000.0`, finite.
  - `cross_fall_pct`: `-50.0..=50.0`, finite.
  - `superelevation.factor_m`: `0.0..=10000.0`; `superelevation.max_pct`: `0.0..=50.0`.
  - `ditch.width_m`: `> 0.0` and `<= 500.0`; `ditch.depth_m`: `0.0..=500.0`.
  - `cut_slope_hv`, `fill_slope_hv`: `0.05..=20.0`, finite.
  - `max_cut_m`, `max_fill_m`: `> 0.0` and `<= 1000.0`, finite.
  - `cut_bench.interval_m`: `> 0.0` and `<= 500.0`; `cut_bench.width_m`: `> 0.0` and `<= 200.0`.
  - `catch_rounding_m`: `0.0..=50.0`, finite.
  - `vertical.max_grade_pct`: `0.1..=100.0`, finite.
  - `vertical.vertical_curve_k_m`: `0.0..=10000.0`, finite.
  - `vertical.elevation_offset_m`: `-1000.0..=1000.0`, finite.
  - `vertical.smooth_window_m`: `0.0..=1000.0`, finite.
  - `vertical.vpi_tolerance_m`: `0.0..=100.0`, finite.
  - `sample_spacing_m`: `0.05..=100.0`, finite.

Version **1**; shape hashed by `cargo xtask check-formats` (name `corridor`). No older version
exists, so there is no migrator. `.road.ron` v1 is frozen and unchanged.
