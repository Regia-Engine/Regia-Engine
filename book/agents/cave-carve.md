# Heightfield cave baking

A bake host enables `regia_phys_core`'s `tools` feature and calls
`tools::cave_carve::carve`. This is a headless Rust tool surface: it takes borrowed geometry and
returns inspectable data. Runtime crates keep the feature disabled. No editor or runtime protocol
method is registered for this optional bake operation.

The inputs are a `HeightGrid`, upward exterior `tops`, downward interior `roofs`, upright `sides`,
`CarveParams`, a `HeightQuantizer`, and `Mode::Strict` or `Mode::Fast`. `split_shell` can classify an
outward-wound mesh into `ShellFaces` using `top_min_ny`. Heights and clearances use world meters;
normal thresholds use unit Y components. The grid must use `HeightInterp::TwoTriangle`, have
positive height scale, finite samples and coordinates, and no overlay patches.

The returned `Carve` contains:

- `map`: an independent raised grid with rebuilt peak bounds, or `None` when no sample is selected.
- `floors`: the former terrain under the hollow and adjoining mouth ground.
- `walls`: solid lintels, steep floor faces and downward raised faces.
- `lintels`: the same lintel faces at the beginning of `walls`, for inspection.
- `holes`: rectangular mouth openings grouped into contiguous row runs.
- `raised`: stored sample indices, world XZ and decoded before/after heights.
- `counts`: selected sample, hollow-cell and mouth-cell counts.

`CarveParams::default()` supplies zero raising/clearance thresholds, a zero shell split, normal
thresholds of 0.5 for floors and ceilings, zero geometry tolerances, and the bounded sample budget.
Set the game's clearances and tolerances explicitly. A zero sample budget disables raising. Once
the budget is full, already-selected samples still accept a higher top; later new samples are
ignored. The hard cap is `MAX_RAISED_SAMPLES`.

`HeightQuantizer::raw_sample(height, height_scale)` returns a raw stored sample. Implement it as a
pure Strict function, using ordinary arithmetic and `DetMath` where needed. The bake decodes
`raw * height_scale` before generating geometry or diagnostics. `IdentityQuantizer` returns
`height / height_scale`; the division and subsequent multiplication can round independently.

Keep the original placed shell collisions in `static_base`. Call `result.merge_into(&static_base)`
to add the derived terrain floors, solid faces and mouth holes through
`StaticTriSet::merged_with_holes`. It preserves the base fingerprint and uses the base set's role
thresholds; align those with the bake thresholds when the same floor classification is needed. Save
both the returned grid
and the merged static set with their existing `DetState` codecs and hashes. Save no bake scratch.
The input grid remains unchanged on success and on error.

Cell triangle vertices and order come from the height grid's `TriangleSource`, including its
chosen diagonal and existing cell holes. Sample/cell keys are ordered by stored column then row.
Solids are emitted as lintels, steep floors, then reversed raised faces. Static-set builds preserve
order within each input list, remove degenerate faces, and assign dense triangle ids. Repeated
cold and prewarmed bakes have the same bits and collision results.

`CarveError::code()` supplies stable host diagnostic codes:

| Code | Meaning |
|---|---|
| `carve_invalid_params` | A non-finite, negative or out-of-range threshold |
| `carve_not_finite` | Non-finite coordinates, samples, decoded heights or grid extents |
| `carve_unsupported_grid` | Interpolation, patches or height scale cannot be represented by this bake |
| `carve_triangle_id_overflow` | Grid triangles cannot have stable `u32` ids |
| `carve_quantization` | Quantizer returned a non-finite raw or decoded height |

Merge failures use the existing `SurfacesError` contract in [Physics core](phys-core.md).

Verification commands:

```text
cargo test -p regia_phys_core --features tools --test cave_carve
cargo test -p regia_phys_core --features tools --test oracle_partner_cave_carve
cargo clippy -p regia_phys_core --features tools --all-targets -- -D warnings
```

The behavior suite covers solid slabs, hollow openings, diagonal lintel coverage, neutral defaults,
quantization, sample limits, input refusals, all four grid diagonal rules with mirrored storage,
and merging into collision queries. The arithmetic oracle compares at least 10,000 deterministic
seeded shells by raw output bits and accepts cell enumeration as an input; it contains no grid
diagonal rule.

`cargo test -p regia_phys_core --features tools --lib twelve_thousand_cave_helper_cases_match_raw_bits`
also compares the normal and clipped triangle coordinates by raw bits, and segment/range results
exactly, on 12,000 seeded cases including degenerate triangles and non-finite index bounds.
