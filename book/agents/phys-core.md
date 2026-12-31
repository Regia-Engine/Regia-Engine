# Physics core (`regia_phys_core`)

`regia_phys_core` is the base of Regia physics v2 (spec 142, ADR-14144): the deterministic math, the
floating-point guard, the state codec and the state hash that every physics layer builds on. It
depends on no ECS, GPU or engine crate (`libm`, `serde` and `tracing` only, with or without the
optional `parallel` feature, which adds no dependency), so a headless server or a
game's own sim links it alone. `regia_detsim` re-exports its `math`, `float`, `fpu` and `state`
modules under the old paths, so code written against `regia_detsim::math` keeps compiling and keeps its
bits.

<!-- ignore-reason: regia_phys_core is not a dependency of the book snippet crate; the crate-level doctest of regia_phys_core runs the same calls -->
```rust,ignore
use regia_phys_core::{DetMath, Mode, PinnedLibm, PortableTrig};

fn heading<M: DetMath>(m: &M, dx: f32, dz: f32) -> f32 {
    m.atan2(dx, dz)
}

let mode = Mode::Strict;
let _fp = mode.enter_step(); // IEEE default FP environment; Some(report) of what it found
let a = heading(&PinnedLibm, 1.0, 1.0);
let b = heading(&PortableTrig, 1.0, 1.0);
assert!((a - b).abs() < 1e-6); // close, but not the same bits: pick one provider per world
```

## `Mode`

| Mode | Promise | Use it for |
|---|---|---|
| `Mode::Strict` | The same bits on every supported target (x86-64 and aarch64, any OS) for the same inputs and the same `DetMath` provider, subject to its NaN contract (`LibmBare` retains host NaN bits). f32 state, no `mul_add`, no std transcendentals, entity-id order, one thread, the IEEE default floating-point environment. | Lockstep and client prediction. |
| `Mode::Fast` | The same solver code, SIMD-wide and threaded; the result does not depend on the thread count but may differ between targets. | Single player and presentation. |

`Mode::enter_step` is the first call of a step. In Strict it puts the calling thread's floating-point
environment back to the IEEE default (round to nearest, no flush-to-zero, no denormals-are-zero) and
returns an `FpEnvReport` of what it found, so a host can log foreign code that changed it; in Fast it
returns `None` and leaves the environment alone. `Mode::bit_identical_across_targets` is `true` only
for Strict; this mode-only query does not inspect the provider's NaN contract.

## `DetMath` and its three providers

`DetMath` is every transcendental a Strict step may call: `sin`, `cos`, `sin_cos`, `atan2`, `acos`,
`exp`, `sqrt`, `sqrt_f64`, `tan`, `asin`, `atan`, `powf`, `exp2`, `exp_m1`, `ln`, `ln_1p`, `log`,
`log2`, `log10`, `cbrt` and `hypot`, plus `name` for logs and replay headers (ADR-14144, ADR-14321).
A world picks one provider when it is made and never changes it; lockstep peers compare the provider
name and its bits version before a match.

| Provider | `name()` | Guarantees | Bits keyed by |
|---|---|---|---|
| `PinnedLibm` (default) | `"pinned-libm"` | Built from `math` (`libm` 0.2.16 exactly, correctly rounded `atan2`), with every NaN result folded to the canonical NaN `0x7fc0_0000` (`0x7ff8_0000_0000_0000` for `sqrt_f64`). Bit-identical across all Strict targets for every output, including NaNs; signed zeros and every non-NaN result are `math`'s bits. | `PINNED_LIBM_BITS_VERSION` (1) |
| `LibmBare` | `"libm-bare"` | `math-bits version 0` (ADR-14321): overrides every `DetMath` method with bare pinned `libm` 0.2.16; `atan2` applies `float::canon_zero` to inputs and `float::canonical_f32_bits` to output; every other method (including `sqrt` and `sqrt_f64`) passes `libm`'s NaN result through untouched. Bit-identical across targets for non-NaN results; a NaN result keeps the host's sign and payload. Opt-in only; `PinnedLibm` stays default. | `MATH_BITS_VERSION` 0 compatibility contract (`tests/libm_bare_matches_oracle.rs`) |
| `PortableTrig` | `"portable-trig"` | Core trig and exp use only `+ - * /`, comparisons, `floor` and the IEEE square root (no libm): a non-finite angle gives `sin 0`, `cos 1`; a non-finite `atan2` input gives `0`; `acos` is `atan2(sqrt((1 - x)(1 + x)), x)`; `exp` is Cody-Waite with a degree-7 polynomial (at most 2 ulp). Inherits the canonical-NaN default bodies for `sqrt`, `sqrt_f64` and the widened methods. Bit-identical across all Strict targets for every output, including NaNs. | Its locked golden tables |

For `PinnedLibm` and `PortableTrig`, `sqrt` (`math::sqrt`), `sqrt_f64` (`math::sqrt_f64`) and all
13 widened methods (`tan`, `asin`, `atan`, `powf`, `exp2`, `exp_m1`, `ln`, `ln_1p`, `log`, `log2`,
`log10`, `cbrt`, `hypot`) share the trait's default bodies, which fold every NaN result to the
canonical NaN while keeping `-0.0` and all non-NaN bits. `LibmBare` overrides every method and
inherits no default body.

Why `PinnedLibm` has its own version: libm makes the NaN of `sin(±inf)`, `cos(±inf)`, `acos`/`asin`
outside `[-1, 1]` and out-of-domain logs/powers by arithmetic on the input, so the hardware picks
its sign (`0xffc0_0000` on x86-64, `0x7fc0_0000` on aarch64). The provider (and the trait's default
bodies) folds those, so at the same `MATH_BITS_VERSION` its NaN bits differ from the raw module's.
`MATH_BITS_VERSION` (2) versions `math`; `PINNED_LIBM_BITS_VERSION` versions `PinnedLibm`, and
every bump of the first that moves a provider function bumps the second.

`regia_phys_core::float` also provides `canon_zero`, `canonical_f32_bits`, `fmin`, `fmax`, `fclamp`
and `total_cmp` beside `det_min`, `det_max`, `det_clamp`, `det_cmp` and `canonical`.
`canon_zero` folds either zero sign to `+0.0` while preserving NaN signs and payloads;
`canonical_f32_bits` folds both zero signs and NaNs. `fmin`, `fmax` and `fclamp` return canonical
zeros and NaNs, and `total_cmp` compares canonical representations. `fclamp` asserts `lo <= hi`,
while `det_clamp` never panics.

### Only the providers call `math`

In this crate, only `det_math.rs` (the providers), `math.rs` and the files under `math/` call the
`math` module. Every other file takes its transcendentals from the world's provider, so a Strict step
cannot mix bits from two providers. `cargo xtask det-scan` enforces it with the `math_bypass` rule
(ADR-14219), in both its text pass and its typed pass; the provider file is the `math_provider` key
of `docs/ci/lockstep-closure.toml`. `math::sqrt` in `portable.rs` is waived on its line, because the
IEEE square root is shared by `PinnedLibm` and `PortableTrig`:

```text
// det-scan: allow(math_bypass): IEEE square root, the same for both providers.
```

A finding looks like any other det-scan finding (`--json` gives the rule id `math_bypass`, the file and
the line).

## `StateHash`

`StateHash` folds a value into the desync hash's word `Mix` in a fixed order: floats through the
canonical float rule (`-0.0` hashes like `+0.0`, every NaN hashes alike), integers as `u64` words, a
slice's length before its items. `state_hash()` is the value alone, seeded with `STATE_HASH_TAG`
(`"RGPHYS01"`). Implementations fold fields in declaration order and never iterate a hash container.

## `Snapshot`

`Snapshot` is the physics name of the raw-bits `DetState` codec (`save` into a `DetWriter`, `load` from
a `DetReader`): every state a Strict step keeps between ticks implements it and `StateHash`, so a
world can be saved, resumed, sent to a joining peer and compared bit for bit. Framed snapshots and the
`SnapshotRing` of checkpoints are in `regia_phys_core::state`. Client-side prediction with rewind over these
checkpoints (`regia_phys_core::predict`) is in [Physics prediction with rewind](physics-prediction.md).

## Checking the bits

`crates/regia_phys_core/tests/det_math_golden.rs` locks a 7-word canonicalized output hash for
`PinnedLibm` and `PortableTrig`: `sin`, `cos`, `sin_cos`, `atan2`, `acos`, `exp` and `sqrt`.
`cargo xtask det-golden` stages it on every leg next to the other det goldens and prints one
`regia-det-golden` line for each of those two providers; two machines agree when the lines match.

`tests/libm_bare_matches_oracle.rs` separately checks all 21 numerical `LibmBare` methods and the
13 widened defaults on both existing providers, plus independent known answers. Run that test
explicitly for compatibility verification. Its version-0 combined hash folds NaNs but preserves
zero signs; within a target the differential checks compare raw output bits.
See [Lockstep math and the determinism scan](lockstep-math.md) for the scan, waivers and the
cross-machine check.

`crates/regia_phys_core/tests/phys_geom_golden.rs` does the same for the ground queries: one locked
word per function, twelve in all (the grid's height, two slopes, normal and peaks; the field's
displacement, displacement at a tick, rate, slope and single wave; the displaced grid; the 1-D noise),
folded raw bits included. It prints
one `regia-det-golden` line per word, so `cargo xtask det-golden` requires and compares all twelve on
every leg (`phys_geom_base_height` ... `phys_geom_gradient_noise_1d`,
[the runners' page](det-golden-runners.md)). The field's words are sums through the wave index: the
test asserts that the golden field has its index and that the index leaves waves out at most points.

## Cargo feature `fp-test-hooks`

`fp-test-hooks` builds `fpu::set_flush_to_zero_for_tests`, which plants flush-to-zero on the calling
thread so a test can prove that a guard (`Mode::enter_step`, the sim host's thread-start guard) resets
it (ADR-8526). It is for dev-dependencies only; never turn it on in a game or a shipped build.

## Host-library verification surface

Math providers and float helpers are pure Rust host APIs; they have no mutable editor or runtime
agent setting. This agent-guide page documents the callable verification surface:
 `cargo test -p regia_phys_core --test libm_bare_matches_oracle --test det_math_golden`.
The differential oracle calls the pinned libm dependency directly, without calling production
wrappers; fixed known-answer cases additionally check exact identities without calling libm or
the oracle. Existing provider hashes and the version-0 combined hash remain locked.

## Ground queries

Movement, ray and character code asks the ground one set of questions, `geom::TerrainHeight`
(spec 142 § 4.2), and never which surface answers it:

| Method | Answer |
|---|---|
| `height(x, z)` | The ground height in meters at world `(x, z)`, displacement included. |
| `base_height(x, z)` | The height without any displacement: the surface as authored. |
| `gradient(x, z)` | The slope `(dh/dx, dh/dz)`, displacement included. |
| `above_run(p0, d, i, j, steps)` | Whether the entire segment from march point `i` to `j` of `steps` along `d` from `p0` stays at or above the surface, so a ray march may skip the steps between. `false` when that cannot be shown cheaply (the default), which only costs the march its skip. |
| `displaced()` | Whether the surface moves with time, so a height read on one tick may differ on the next and must not be cached across ticks. `false` by default. |

The three height methods return `None` where the surface has no ground at all (off its map, or a hole
cut in it). A grid clamps to its edge instead and always answers.

Four surfaces implement the trait:

- **`geom::height::HeightGrid`**, a lattice of square cells with `cols x rows` f32 samples, row-major
  (`samples[iz * cols + ix]`). `HeightGrid::new(frame, interp, cols, rows, samples)` refuses a grid
  under 2 x 2, a wrong sample count and a spacing that is not a finite number above 0
  (`HeightGridError`). A `GridFrame` places it: `origin` (the low corner directly — pass `[0.0, 0.0]`
  or `[corner_x, corner_z]` for a corner-origin grid, or `[-extent_x / 2, -extent_z / 2]` for a
  centred grid), `spacing`, `mirror_x` (column 0 at the `+x` edge), `height_scale: Scale`
  (`Scale::Mul(f)` for `sample * f`, default `Scale::IDENTITY = Scale::Mul(1.0)`, or `Scale::Div(d)`
  for exact IEEE `f32` `sample / d`, which is not bit-identical to `sample * (1.0 / d)`), and the
  `GridConvention` (`SpanNMinus1`: `n` samples span `extent`, both edges sampled; `SpanN`: they span
  `n` cells and the far edge is unsampled).
  - Heights come from `HeightInterp`: `Bilinear`, `BilinearDiff`; `TwoTriangle { diagonal, tie, form }`,
    which says which diagonal splits each cell (`Diagonal::Rising`, `Falling`, `CheckerRising`,
    `CheckerFalling`), which triangle owns the diagonal's points, and how the plane is evaluated
    (`TriangleForm::Barycentric`, `TriangleForm::Corner`, or `TriangleForm::Origin`, which evaluates
    `(h00 + u * du) + v * dv` from the cell's `(0, 0)` sample; the rustdoc gives each form's exact
    operation order); or `Custom(CustomInterp)`, your own height and slope functions.
  - Boundary and cell-index rules: `with_edge_rule(EdgeRule)` supports `Clamp` (default, flat past
    the border), `NoneOutside`, `Wrap`, `Extrapolate` (extends the nearest edge cell's triangle plane
    linearly past the border; out-of-range sample reads clamp to the edge sample), and
    `Custom(EdgeRuleFn)`. `with_cell_rule(CellRule)` picks `Floor` (default, floors
    `(coord - origin) / spacing`) or `TruncateWorld` (truncates `coord / spacing` toward zero
    relative to `trunc(origin / spacing)` with signed local offset `k - index`).
  - `gradient` uses the owning triangle's slope for two-triangle grids and the supplied slope
    function for custom grids; bilinear grids use central differences at `x ± spacing` and
    `z ± spacing`. `footprint_gradient` is the slope of the uniform cubic
    B-spline over the 4 x 4 samples around the point, so it has no kink at a cell edge.
    `normal(gradient)` is the unit up-facing normal.
  - `peaks()` keeps the highest sample of each tile. `peak_between(a, b)` is a height at or above the
    undisplaced surface under a level segment, and `above_run` uses it to let a ray march skip. A
    custom interpolation is bounded only while its `within_cell` is `true`; under
    `EdgeRule::Extrapolate` a segment must stay inside the grid to skip, and under
    `CellRule::TruncateWorld` the origin must be cell-aligned (negative world coordinates use the
    derived conservative `[-1, 1] x [-1, 1]` tile upper bound and multiply the margin by
    `PeakBound::negative_side_scale`, default `1.0`).
    `with_peak_bound(PeakBound { tile_cells, pad_cells, relative, absolute, margin,
    negative_side_scale })` sets the tile split size (`tile_cells`), padding, margin coefficients,
    `PeakMargin` (`TopAndLowest`, the default `(top + (|top| + |lowest|) * relative) + absolute`, or
    `TopOnly`, `(top + |top| * relative) + absolute`; see `PeakBound::top_margin`), and
    `negative_side_scale`. `HeightGrid` and `HeightField` snapshots are version 3; a grid that
    uses one of these options adds an extension block, and version 2 frames go through
    `upgrade_height_grid_snapshot` / `upgrade_height_field_snapshot` (ADR-15911, ADR-16752).
    The bound assumes a finite frame and decoded samples. Margins are unchecked caller
    parameters: use finite, nonnegative values large enough to cover rounding. `within_cell` is the
    promise that a custom callback never exceeds its cell's highest decoded sample.
- **`field::DisplacementField`**, traveling fronts and expanding rings (`DisplacementWave`) summed in
  creation order on one tick. `DisplacementField::new(tick, tick_hz, waves)` takes a wave with a
  `dir` as a front that runs along that unit vector at `speed` m/s for `life` seconds, and a wave
  without one as a ring whose crest travels from `start_offset` to `radius` over
  `ramp_up + ramp_down`. A ring rises to `max_height` over `ramp_up` and falls over `ramp_down`;
  a front holds its strength between its ramps when its `life` is long enough. The cross-section
  is its `WaveProfile` (`Bell`, `RaisedCosine`, `CosineSquared` or `Custom(ProfileFn)`), and
  `FrontCut::{ByProfile, Cut, Round}` says whether a
  front is cut behind its start and faded in over `start_fade` meters. `displacement(x, z)`,
  `displacement_at(x, z, tick)`, `rise_rate` and `gradient(x, z, step)` read the sum. On its own the
  field implements `TerrainHeight` as the displacement over flat ground at height 0, with a slope from
  central differences at `x ± 1 m` and `z ± 1 m`.
  - A `WaveIndex` over each wave's reach box lets a query sum only the waves that can reach the
    point, with the same bits as the full sum. `index()` is `None` while a live wave cannot be
    bounded, which happens for a front whose `dir` is not a unit vector; every query then sums every
    wave. `DisplacementWave::default()` displaces nothing.
- **`geom::height::DisplacedGrid`**, a `HeightGrid` and a `DisplacementField` together: the grid's
  base with the field's sum added. Its `above_run` skips only while the field has no wave, because
  the peak tiles bound the undisplaced samples alone.
- **`regia_world_geom::ground::GroundLattice`**, the cooked triangle lattice: the same heights as
  `ground_at` and the owning triangle's slope, `None` off the map, never displaced. It has no peak
  tiles, so its `above_run` always says no.

### Supplying your own surface

Implement `TerrainHeight` for your type. `height`, `base_height` and `gradient` are required; the
other two have defaults.

<!-- ignore-reason: custom terrain implementation example; regia_phys_core is not a dependency of the book snippet crate -->
```rust,ignore
use regia_phys_core::geom::TerrainHeight;

/// A floor at y = 0 that never ends.
struct FlatFloor;

impl TerrainHeight for FlatFloor {
    fn height(&self, _x: f32, _z: f32) -> Option<f32> {
        Some(0.0)
    }
    fn base_height(&self, _x: f32, _z: f32) -> Option<f32> {
        Some(0.0)
    }
    fn gradient(&self, _x: f32, _z: f32) -> Option<[f32; 2]> {
        Some([0.0, 0.0])
    }
}

// Written against the trait, movement code takes a grid, a displaced grid, the lattice or your ground.
fn ground_height(ground: &impl TerrainHeight, x: f32, z: f32) -> Option<f32> {
    ground.height(x, z)
}
```

Return `None` where there is no ground rather than a sentinel height, and keep the implementation
Strict (the rules of [Lockstep math and the determinism scan](lockstep-math.md)): `+ - * /`,
comparisons, the exact rounding functions and `det_min`/`det_max`, with every square root and cosine
through the `DetMath` provider. To change a shape rather than the surface, use the hooks:
`HeightInterp::Custom(CustomInterp)` for an interpolation the families do not express,
`WaveProfile::Custom(ProfileFn)` for a cross-section, and the `field::Noise1d` trait for another 1-D
noise.

### Checking ground-query bits

`crates/regia_phys_core/tests/phys_geom_golden.rs` does the same for the ground queries: one locked
word per function, twelve in all (the grid's height, slopes, normal and peaks; the field's
displacement, rate and slope; the displaced grid; the 1-D noise), folded raw bits included. It prints
one `regia-det-golden` line per word, so `cargo xtask det-golden` requires and compares all twelve on
every leg (`phys_geom_base_height` ... `phys_geom_gradient_noise_1d`,
[the runners' page](det-golden-runners.md)). The displacement sums use the wave index;
`wave_at_age` samples individual waves. The test asserts that the golden field has its index and
that the index leaves waves out at most points. At every golden point, the indexed and full sums
also agree bit for bit on the current and previous ticks.

## Static triangle sets and the `TriIndex` seam

`regia_phys_core::geom::tris::StaticTriSet` (spec 142 § 4.3, ADR-14295, ADR-14355) holds the static
triangles of a level: floors, walls and solid ceilings as `u32` ids in insertion order, plus the
even-odd terrain hole polygons that hide the heightfield. A uniform XZ grid lists each triangle in
every cell its box touches. `geom::tri_index::TriIndex` is the seam a query collects candidates
through: the set's own grid, a `BvhTriIndex`, or an index of your own. The crate has no agent server,
so there is no protocol method for it: an agent reaches these queries through the Rust API and the
tests listed at the end of this section.

<!-- ignore-reason: regia_phys_core is not a dependency of the book snippet crate; crates/regia_phys_core/tests/static_tris.rs runs the same calls -->
```rust,ignore
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet, SurfaceLimits, SurfacesError};

// Two floor triangles covering [0, 4] x [0, 4] at y = 2, and a hole in the terrain under them.
let floor = [
    [[0.0, 2.0, 0.0], [4.0, 2.0, 0.0], [4.0, 2.0, 4.0]],
    [[0.0, 2.0, 0.0], [4.0, 2.0, 4.0], [0.0, 2.0, 4.0]],
];
let hole = vec![[1.0, 1.0], [2.0, 1.0], [2.0, 2.0]];
let params = LayeredGroundParams::default();
let set = StaticTriSet::new_with(&floor, &[hole], params).expect("floor builds");

assert_eq!(set.highest_floor(2.0, 2.0, 3.0).map(|f| f.0), Some(2.0)); // height, upward normal
assert!(set.in_hole(1.5, 1.5)); // the terrain is hidden there, the floor still answers
assert_eq!(set.triangles()[0].role(), regia_phys_core::geom::tris::TriRole::Floor);

// A floor 200 km long needs more cells than max_axis_cells along x: refused, never truncated.
let long = [[0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [200_000.0, 0.0, 0.0]];
assert!(matches!(
    StaticTriSet::new(&[long], &[]),
    Err(SurfacesError::TooManyAxisCells(25_001))
));
let _ = SurfaceLimits::REGIA.max_axis_cells; // 16,384 cells of `params.cell` metres per axis
```

### Building: what is refused, and when

Triangle and hole input caps are checked before copying their data, and combined merge caps before
allocating merge buffers. Grid caps are checked before allocating index buffers. A restore may
allocate validated polygon metadata and error text, but refuses an oversized hole vertex count
before reserving its vertex buffer. `build` (and `new`, `new_with`) return a `SurfacesError`:

| Input | Error |
|---|---|
| A `LayeredGroundParams` field that is not finite, `cell <= 0` or `edge_slack < 0` | `InvalidParams` |
| A triangle or hole coordinate that is `NaN` or infinite | `NotFinite` |
| A triangle with finite vertices whose cross product or its squared length overflows | `NormalOverflow` |
| More triangles than `SurfaceLimits::max_triangles` | `TooManyTriangles(count)` |
| An axis that needs more cells than `max_axis_cells` (an overflowed extent counts as `usize::MAX`) | `TooManyAxisCells(cells_needed)` |
| More grid cells than `max_cells`, more triangle-to-cell references than `max_references` | `TooManyCells`, `TooManyReferences` |
| More hole polygons than `max_holes`, more hole vertices in total than `max_hole_vertices` | `TooManyHoles(count)`, `TooManyHoleVertices(count)` |
| A hole with fewer than three points, at its index in the list | `BadHole(index)` |

A triangle with twice its XZ area at most `1e-9` is dropped as zero-area, not refused.
`merged_with_holes` checks the combined triangle count, the combined hole count and vertices and the
new holes first, then builds. A snapshot (`DetState`, tag `stattris`, version 2) refuses the same
input at restore with `bad_value`, bounded by the limits the stream itself carries, and a version 1
frame with `bad_version`.

### Querying: one candidate rule for every index

| Query | Answers | Candidates |
|---|---|---|
| `highest_floor`, `highest_floor_hit` | Highest floor at or below `reach` (height, upward normal, id); equal heights go to the smallest id | The `slack_margin` square |
| `standing_floor` | Highest floor whose normal points up | The `slack_margin` square |
| `overhead` | Lowest roof (floor or downward ceiling) above `y + overhead_clearance_eps` and at or below `y + reach` | The `slack_margin` square |
| `floors_at`, `floor_hits_at` | Every floor height (and normal, id) over the point, in ascending id order | The `slack_margin` square |
| `segment_hit` | Earliest `s` in `[0, 1]` where `p0 + s * d` meets a triangle (Moller-Trumbore), either side | The exact 3-D box of the segment |
| `roof_near`, `wall_near` | Whether a roof (a wall or ceiling) comes within `radius` of a point or XZ segment across a height band | The exact 3-D box of the band |
| `in_hole`, `within`, `any_within`, `at` | Even-odd hole test; raw grid cell scans | Cells touched |

Each query has a `_with` twin that takes any `TriIndex` (`highest_floor_with`, `overhead_with`,
`floors_at_with`, `segment_hit_with`, `roof_near_with`, `wall_near_with`, ...) and a scratch
`Vec<u32>`. A direct query and its `_with` twin share one narrow phase and one candidate rule, so the
answer is the same through the grid, a linear scan, a reversed order or a BVH, and at any cell size:

- The barycentric test of `height_on_tri` accepts a point within `edge_slack` of a triangle. That
  region is the triangle scaled about its centroid by `1 + 3 * edge_slack`, which leaves the
  triangle's XZ box by at most `3 * edge_slack` times the box's larger extent. `slack_margin()` is
  that bound plus eight f32 ulps of the largest extent in the set. Column queries gather the square of
  that half-width: a `_with` query asks its index with `query_box` on the square (unbounded in `y`),
  and the direct query borrows its cell's list when the square lies in one cell, lazily filtering
  each id by the same box-overlap predicate without allocating. Multi-cell queries use the set's
  own `query_box`.
- `segment_hit`, `roof_near` and `wall_near` take no slack. Their direct form is their `_with` form
  over the set's own `TriIndex`, the exact 3-D box of the segment or band.
- `TriIndex::query_column` keeps its contract (the exact XZ box); the column queries do not use it.

A nearly collinear triangle can make raw `height_on_tri` arithmetic accept a distant point through
cancellation. Column queries still require the triangle box to overlap the slack square before
evaluating that arithmetic, so this numerical artifact cannot make direct and indexed queries differ.

### What is hashed and saved

`StateHash` folds the base `fingerprint()`, every `LayeredGroundParams` field in declaration order
except `cell` (the whole of `SurfaceLimits` included), the triangles with their role flags and the
holes. Two sets with one different tolerance, threshold or cap never hash alike. The CSR arrays, the
cell size and the slack margin are derived: they are rebuilt on load and not hashed, so two sets that
differ only in `cell` hash alike. `MeshGroundSet` hashes every `MeshGroundParams` field the same way.

### Checking it

```text
cargo test -p regia_phys_core --test static_tris
cargo test -p regia_phys_core --test oracle_partner_static_tris
cargo test -p regia_phys_core --test phys_static_tris_golden
cargo test -p regia_agent --test static_tris_alloc
```

`static_tris` holds the refusals (axis cap, hole caps, non-finite normals), the state-hash coverage
and the tolerated-edge sweep (154 points through five indexes at two cell sizes). The oracle compares
every function with a reference copy over at least 10,000 seeded cases, bit for bit. The golden locks
six Strict and Fast words; its two state-hash words still need review after the hash layout change.
`static_tris_alloc` runs under the counting allocator: builds and merges over the tested input caps
allocate nothing, restore errors use bounded metadata and error storage, and a single-cell column
query allocates nothing.


## World geometry and Stage 0 displacement hook

Physics v2 unifies collision shapes, static triangle indexes, height grids, layered terrain, and
runtime height-field displacements in `regia_phys_core` (spec 142 § 4.4, ADR-14309):

- **One shape enum (`geom::shape::Shape`)**: `Sphere`, `Capsule`, `Hull` (boxes are hulls),
  `HalfSpace`, `Mesh`, `HeightField`, and `Compound`. Authored `geom::model::ConvexPart` and
  `CollisionModel` values convert deterministically via `Hull::from_convex_part`,
  `Shape::from_convex_part`, and `Shape::from_collision_model`.
- **Two-layer triangle access (`TriIndex` + `TriangleSource`)**:
  - `geom::tri_index::TriIndex` returns dense `u32` candidate triangle ids for a box or column.
    `geom::mesh::{MeshData, Mesh}` implement it in BVH DFS order; `geom::mesh::BvhTriIndex` indexes
    any external triangle slice without renumbering `u32` ids `0..len`; `geom::tris::StaticTriSet`
    indexes its triangles in ascending id order via its CSR grid. Two indexes over the same triangle
    list return identical sorted candidate sets.
  - `geom::tri_source::TriangleSource` yields full `SourceTriangle`s (vertices, id, edge flags,
    material) for narrowphase and queries. `Mesh`, `HeightGrid`, `HeightField`, `LayeredTerrain`,
    `StaticTriSet`, and `IndexedTriSource<'a, I: TriIndex>` (`StaticTriSet::as_triangle_source_with`)
    all implement it.
- **Single widened `HeightGrid` and `LayeredTerrain`**:
  - One `geom::height::HeightGrid` handles both `GridConvention::SpanNMinus1` (`width / (n - 1)`) and
    `GridConvention::SpanN` (`width / n`), with `HeightInterp::{Bilinear, BilinearDiff, TwoTriangle,
    Custom}`, `EdgeRule::{Clamp, NoneOutside, Wrap, Custom}`, `PatchRule::{MinWithGrid, MaxWithGrid,
    Replace, Add, Custom}`, `HeightPatch` / `HeightPatchView`, and cell masks (`CELL_SOLID`,
    `CELL_HOLE`, `CELL_SHAFT`).
  - `geom::terrain::LayeredTerrain` combines a base `HeightGrid` with extra floor/wall/ceiling layers
    and hole polygons in a `StaticTriSet`, implementing `TerrainHeight` and `TriangleSource` in one
    ascending id space.
- **Stage 0 displacement hook (`field::HeightDeltaField` + `World::step`)**:
  - Enqueue craters, raises, explicit vertex deltas/overrides, or analytic `DisplacementWave`s on a
    static `Shape::HeightField` body with `World::queue_displacement_edit(body_id, edit)`, or apply a
    custom integer-mm `HeightDeltaHook` via `World::apply_displacement_hook(body_id, &hook)`.
  - At Stage 0 (**Displace**) of `World::step`, before broadphase pairs and narrowphase, queued edits
    apply in queue order and attached waves advance to `step_count + 1`. Affected height-field bounds
    refresh, contact recycling and mesh caches on touched height fields invalidate, sleeping bodies
    whose fat AABBs overlap the dirty cells' wake boxes wake in ascending `BodyId` order, and
    `World::last_dirty_cells()` exposes the strictly ascending `(BodyId, DirtyCell)` list for debris
    re-settling.
  - Queued edits, integer-mm deltas, attached waves, and `last_dirty_cells` are saved in `Snapshot`
    and folded into `StateHash`; derived BVH and CSR indexes are rebuilt on load and never hashed.


### Geometry persistence and query contracts (ADR-14404)

`MeshData` saves canonical vertices, stored triangle IDs, materials and adjacency. Restore validates
indices and table lengths/offsets and builds a balanced BVH over contiguous stored ID ranges without
renumbering. BVH nodes, bounds and tree shape are excluded from its state hash. `StateHash` reads
current canonical fields; there is no mutable cached fingerprint. Diagnostic `to_bvh_bytes()` still
includes the derived layout. `MeshData`, `Mesh`, `Shape` and `Compound` use snapshot version 2; `HeightGrid`, `HeightField`
and `LayeredTerrain` use snapshot version 3 (ADR-15910); `World` uses snapshot version 5. Version 1
returns `bad_version`, not a truncation error. Runtime snapshots are build-specific and are not
frozen asset content.

Grid peak bounds, all static-triangle parameters and inactive displacement settings enter hashes.
Grid patches precede `patch_rule`; hull topology arrays precede volume and inertia in declaration
order. The authored hull entry cap applies before deduplication, so duplicate inputs count.

Polygon cuts suppress each closed grid cell touched by their interior or boundary, including both
triangles; `PolygonOnly` ignores the cell mask in every query. Patch rules combine at collision
lattice vertices before triangulation, and bounds use the same vertices. A patch finer than the
lattice is approximated by those triangles. `unit_m` scales every deformation edit coordinate,
radius and magnitude despite the historical `_mm` names. Positive radii/magnitudes up to
`i32::MAX` are supported; wide arithmetic precedes final saturation to configured delta limits.

`HeightInterp::Custom`, `EdgeRule::Custom` and `PatchRule::Custom` carry stable caller-chosen
`u64` keys (`CustomInterp::key`, `EdgeRuleFn::key`, `PatchCombineFn::key`, constructible with
`new` or `named` via `custom_hook_key`, ADR-15910). `StateHash` folds each custom hook's key (plus
`CustomInterp::within_cell`), never function pointer addresses, so hashes are portable across
processes and architectures while distinguishing hooks. Snapshots write the key after custom tags
2, 3 and 4; restore through `HeightGrid::load_with_hooks` / `restore_with_hooks` (and the matching
methods on `HeightField` and `LayeredTerrain`) with a `HeightGridHooks` registry or custom
`HeightHookResolver`. Unknown keys fail with `bad_value` naming the missing hex key, and
`upgrade_height_grid_snapshot` / `upgrade_height_field_snapshot` /
`upgrade_layered_terrain_snapshot` migrate built-in v2 frames to v3 while rejecting old unkeyed v2
custom tags (2, 3, 4) with `bad_value`. Custom wave profiles and custom floor selectors remain
outside the portable hash/snapshot contract and must still be reattached separately.

### D2 library acceptance surface

D2 is library-only: it adds no `regia_agent` dispatcher method. Hosts expose their simulation through
the existing `sim.det_debug_draw` observation mechanism; it does not construct these library fixtures.
The acceptance checks exercise the library directly: `phys_world_geom_golden` builds model/terrain
shapes, compares Strict/Fast state hashes, queues and applies Stage 0 displacement, restores snapshots
and checks continuation. `world_geometry_regressions` tests the query and serialization edge contracts.
Agents run these commands through the build machines build slot and assert successful exit and the printed
`PLATFORM LEGS` words; no screenshot or editor `wait_until` proves these headless arithmetic contracts.

```sh
cargo test -p regia_phys_core --test world_geometry_regressions
cargo test -p regia_phys_core --test phys_world_geom_golden --test mesh_contact_acceptance -- --nocapture
cargo test -p regia_world_geom --test phys_core_bridge
```

Snapshot error codes are `bad_version` for an older layout and `bad_value` for invalid geometry or
adjacency; framing errors retain `truncated`, `length_limit`, `bad_tag` and `bad_hash`.

## Angular joint checks

The standalone `JointHarness` checks solver behavior before the facade exposes joint controls through
agent methods. Run `cargo test -p regia_phys_core --lib joint::tests_s5b -- --nocapture` for the impact,
locked-D6, spring, motor-cap and snapshot cases. The impact checks inspect every integrated substep,
including the initial hit, against separate swing/twist reference-response envelopes. Settled one-degree
bars remain unchanged; ADR-14375 records the Soft Step coefficients, measured peaks and rounding
margins. Angular position motors use exact axis-angle restoring error and project
onto enabled position axes (ADR-14375); this differs from the upstream imaginary-part spring law.

For `SixDofJointDef`, use `SwingType::Pyramid` for a nonzero Y/Z rotational lock or asymmetric swing
limits. Cone mode replaces Y/Z ranges with `[-max(0, upper), max(0, upper)]`; equal positive bounds
therefore become a symmetric range. `make_fixed_axis` still requests a zero lock in either mode.

## Cargo feature `parallel`

`parallel` (off by default) lets `Mode::Fast` steps run on threads. Threading and SIMD are local
execution settings, not world state: they live in `ExecConfig`, set with `World::set_exec_config` and
read with `World::exec_config`, and are never saved in a snapshot or folded into the state hash.
`ExecConfig::worker_count` (default `1`) sets how many workers a Fast step asks for, and
`ExecConfig::simd_width` (default `SimdWidth::Auto`) picks the contact solver's lane backend: `Auto`
takes AVX2 8-wide or SSE2 4-wide on x86-64 and NEON 4-wide on aarch64; `W4`, `W8`, `Scalar4` and
`Scalar8` force one. The crate creates no threads: the host owns the pool. A host registers its
pool-backed `TaskExecutor` once with `set_default_executor` (the first registration stays for the
process; the call returns `false` after that), and with multiple workers `World::step` uses it when a
stage has enough contacts for parallel work. `regia_physics` registers the engine's compute pool
(`ComputeExecutor`). With no executor registered, `World::step` runs on the calling thread.
`World::step_with` takes an executor per call instead.
Collision detection counts its awake contacts against `ExecConfig::min_parallel_collisions`, and the
solver counts its colored contacts against `ExecConfig::min_parallel_contacts` (defaults
`MIN_PARALLEL_COLLISIONS` and `MIN_PARALLEL_CONTACTS`). Each stage runs on the calling thread below its
threshold. Overflow contacts and collision detection with a
host pre-solve callback also run on the calling thread. Without the `parallel` feature,
`World::step` uses the serial executor. A host can supply its own executor through `World::step_with`.

`World::set_stage_clock` gives the world a clock to read between the stages of a step;
`World::stage_times` then returns the last step's split (`StageTimes`: broad phase, narrow phase,
solver, finalize, events) in the clock's unit. The core reads no clock of its own, and the times never
reach the state hash or a snapshot. `regia_physics` installs a clock and reports the split in
[`physics.stats`](physics.md#world-stats-and-determinism).

`Mode::Strict` runs scalar lane groups on the calling thread and never invokes the task executor.
Fast defaults to wide groups (`ExecConfig::wide_solver = true`); setting it to `false` uses individual
scalar rows with the same expressions. Each color groups single-manifold contacts without hit events.
Multiple manifolds and hit-event rows stay scalar in that color; overflow stays serial and first.
Per-axis masses carry motion locks, including planar locks. Joints and substep hooks run serially
between contact stages. Non-default priority or island-substep schedules use scalar rows throughout,
with the same arithmetic. These execution choices do not select a different contact model.

`cargo test -p regia_phys_core --features parallel --test wide_threads` checks every width at 1, 2, 4
and 8 workers (and more) against the Fast `Scalar4` single-worker run, step by step, including workers
that start late and 64 workers on fewer cores.

A custom `TaskExecutor` must start worker `0` without waiting for any other worker to return (running
it on the calling thread does this); workers `1..` may start late or after worker `0` has finished.

## Mesh-contact admission and inspection

Mesh contacts are a host-owned physics-core API, below the dispatcher. No new agent method is
registered. Hosts inspect `World::manifolds` and `World::contacts_between`, then expose their own
simulation state through the existing simulation inspection/debug surface. The core acceptance tests
exercise this library boundary directly; they do not claim dispatcher-level coverage.

Build `MeshData` from `MeshDef` or a factory. Invalid counts, weld ranges, non-finite derived
geometry and inconsistent stored topology are rejected. `Mesh::with_scale` and
`HeightField::from_grid` return `Option` and refuse inputs whose scaled geometry is not finite.
Height-field collision accepts clamp or outside-rejection edges; wrap and custom edges are refused,
and raw grid sources return no triangles for them. Bilinear and custom interpolation collide as the
rising-diagonal triangle pair, and attached patches do not change the collision surface. Triangle
material ids remain metadata; contacts mix body materials. Candidate reuse is keyed on the source
pose, including transformed compound children.

A mesh snapshot stores the canonical mesh fields only. Restore validates them and rebuilds the
triangle tree, tree height, bounds and material count, so a snapshot cannot carry a tree that
disagrees with its triangles. Contact, height-grid and terrain layouts advance to version 2 and the
world snapshot to version 4 (ADR-14372, ADR-14729). Older frames return `bad_version`, malformed
mesh bodies return `bad_value`, and incomplete bodies return `truncated`; no content migrator
applies. Start a fresh replay/network snapshot with the current build.

```text
cargo test -p regia_phys_core --test mesh_state_versions --test height_collision_admission
cargo test -p regia_phys_core --lib admission_tests
cargo test -p regia_phys_core --lib narrow::mesh_contact::tests
cargo test -p regia_phys_core --test mesh_store_acceptance --test mesh_contact_acceptance
```

The focused fixtures cover convex ridges, concave valleys, saddle fans, boundaries/holes, reversed
folds and reflected nonuniform scales. Existing deterministic scene words remain the parity reference.

## Motion locks, user data and recycle distance (ADR-14728)

Library-only; there is no protocol method. A host calls these on its `World`:

- `World::set_motion_locks(id, MotionLocks { .. })` locks any of a body's linear and angular axes
  (`MotionLocks::FIXED_ROTATION` locks all three angular axes). A locked axis has zero inverse mass or
  inverse inertia, and the step keeps its velocity and displacement at exactly zero, so a locked
  coordinate stays bit-identical across steps. Setting new locks wakes the body and clears the velocity
  on the newly locked axes; later velocity setters, impulses and target transforms drop their locked
  components. A dead id is ignored, and `motion_locks` returns `MotionLocks::NONE` for it.
- `World::set_user_data(id, u64)` / `user_data(id)` store a host value per body (0 for a dead id).
- `World::set_contact_recycle_distance(d)` sets how far a pair may move before its manifold is rebuilt
  (0 always rebuilds; non-finite input is ignored; negative clamps to 0 and anything above 1e9 m to
  1e9 m, the largest distance a snapshot restores).

All three are saved and hashed, in the optional `WCMP` section of world snapshot version 4, written last
after `EVTS` and `SNSR`. That section exists only when some value differs from its default, so a world
that never sets them keeps its old state hash. User data is also carried by the `EVTS` section, which
loads first; both copies hold the same value. Version-3 snapshots are refused, because version 4 also
changed the mesh contact cache and height-grid layouts (ADR-14729);
`world_snapshot::upgrade_world_snapshot` passes a current frame through unchanged and refuses older
ones. `RecordedWorld` records the three setters as command-log tags 8, 9 and 10 (tag 7 is the body
definition with event fields).

Check it with `cargo test -p regia_phys_core --test world_motion_locks --test world_snapshot`.

## Contact events across a frame

A host that runs several `World::step` calls per rendered frame can keep every step's contact events
in one list: `world.set_frame_events(Some(map))` turns the frame list on, each step appends its sorted
`TickEvent`s (each carries `step`, the world's `step_count` after that step), and
`world.frame_events()` reads them in step order until `world.clear_frame_events()`. A pair that
begins, ends and begins again inside one frame appears three times. Details and checks are in
[the tick event stream](phys-core-tick-events.md#frames-several-steps-per-frame).

## Contact energy

Both contact pipelines are held to one rule: contact never adds energy (ADR-14778).

- **Solver world** (`World`): `WorldDef::contact_hertz` has a safe range of `0 ..= substep_rate / 8`
  (`substep_rate = substeps / dt`; a priority substep context clamps at its own finer rate). The step clamps a request into it; `WorldDef::max_contact_hertz(dt)`
  and `WorldDef::effective_contact_hertz(dt)` report the limit and the stiffness a step will use. A
  negative or NaN stiffness, damping ratio or `contact_speed` runs as `0`. A body found overlapping
  leaves no faster than `contact_speed`, because the relax stage keeps the position correction and drops
  the push-out velocity.
- **Hookable step** (`collide::step::step_contacts`): the default response under
  `ResponseRule::EnergySafe` (the default rule) never ends a step with more kinetic energy than it began
  with. `ResponseRule::Legacy` and game response hooks are outside this rule.

There is no agent-protocol method: the host owns both pipelines. Check them headless with
`cargo test -p regia_phys_core --test energy_acceptance -- --nocapture`, which prints the measured exit
speeds, energy rises and bounce heights.

## Platform solver diagnostics

`ExecConfig::force_scalar_sat` (default `false`) forces the scalar hull SAT during a Fast step while
leaving `simd_width` and `worker_count` intact. Strict always uses scalar SAT. This is a host-owned
physics-core API below the agent dispatcher: set it with `World::set_exec_config`, inspect it with
`World::exec_config`, and read `World::last_solve_stats`. No new dispatcher method is registered.
Like the other execution settings it is excluded from hashes and snapshots. Restoring into a live
world retains its local settings; restoring into a new world uses the defaults.

`SolveStats::wide_rows` counts contact manifold rows prepared in lane groups. `scalar_rows` counts
contact manifold rows prepared individually. Neither counter includes padding, joints, repeated
iterations or repeated substeps. Sum them over a scene to include activity before bodies sleep.

Run `cargo test -p regia_phys_core --features parallel --test phys2_platform_legs -- --nocapture`.
Each scene prints four `PHYS2_LEG` lines before checking any digest: `strict`, `fast_scalar`,
`fast_native`, and `fast_native_scalar_sat`. Native Fast requests four workers with `parallel`, one
otherwise. Compare the hash (and snapshot FNV/length when present) with the Strict pin on every
shipping device. A mismatch only in `fast_native` identifies the wide collider; a mismatch in both
native variants also implicates solver execution. Zero `wide_rows` in a Fast scene with contacts
fails coverage. The pinned wagon run has suspension constraints but no contact rows; it checks
parity without requiring a positive wide-row count. Strict retains its cross-target contract; Fast is
claimed only on platforms where these lines pass. Device verification follows the combined solver
and rest-contact changes; build-host results do not substitute for those device legs.

## Articulation links in the world

An articulation is a tree of links held together by joint coordinates, so its joints cannot stretch
(`regia_phys_core::articulation`, ADR-16971). `World::create_articulation` puts one in a world:
every link gets an ordinary dynamic body, so links collide, stack, sleep, raise events, answer
queries and are saved like any other body (ADR-16988). This is a host-owned core API below the
agent dispatcher. The one protocol surface is [`physics.stats`](physics.md#world-stats-and-determinism),
which reports `articulations`, `articulation_links` and `articulation_rows` (the generalized
degrees of freedom, summed).

<!-- ignore-reason: regia_phys_core is not a dependency of the book snippet crate; crates/regia_phys_core/tests/articulation_contacts.rs makes the same calls -->
```rust,ignore
use regia_phys_core::articulation::{ArticulationLinkDef, JointKind, LinkJoint, WorldArticulationDef};
use regia_phys_core::linalg::Transform;
use regia_phys_core::{BodyDef, BodyType, Quaternion, Shape, ShapeDef, Vec3, World, WorldDef};

let mut world = World::new(WorldDef::default());
world
    .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(Shape::half_space(Vec3::Y, 0.0))))
    .expect("floor");

let at = |p: Vec3| Transform::new(p, Quaternion::IDENTITY);
let board = || BodyDef::new(BodyType::Dynamic, Vec3::ZERO, ShapeDef::new(Shape::cuboid(0.3, 0.1, 0.2)));
// Two boards joined by a hinge about z, lying on the floor. The root is free; the second board's
// joint frames put the hinge on the shared edge.
let def = WorldArticulationDef {
    links: vec![
        ArticulationLinkDef {
            key: 0,
            parent: None,
            joint: LinkJoint::new(JointKind::Free, at(Vec3::new(0.0, 0.11, 0.0)), Transform::IDENTITY),
            body: board(),
            collide_with_parent: false,
        },
        ArticulationLinkDef {
            key: 1,
            parent: Some(0),
            joint: LinkJoint::new(JointKind::Revolute, at(Vec3::new(0.3, 0.0, 0.0)), at(Vec3::new(-0.3, 0.0, 0.0))),
            body: board(),
            collide_with_parent: false,
        },
    ],
    positions: Vec::new(),
};
let id = world.create_articulation(&def).expect("two boards");
let far_board = world.articulation_link_body(id, 1).expect("link 1");
for _ in 0..120 {
    world.step(1.0 / 60.0);
}
assert!(world.position(far_board).y < 0.2);
assert_eq!(world.articulation_link_count(), 2);
```

What a host needs to know:

- **Link bodies.** A link's mass, center of mass and inertia are those of its body; the body must be
  dynamic, and the position, rotation and velocities in its definition are ignored (the joints place
  the link, at rest). `World::articulation_link_body(id, key)` gives the body of a link and
  `World::body_articulation(body)` the articulation a body belongs to. Read poses and velocities
  from the bodies as usual. Set the state of a tree with `World::set_articulation_positions` and
  `set_articulation_velocities`, and its motors, limits, friction and joint forces through
  `World::articulation_mut(id)` (`axis_mut`, `joint_forces_mut`). A force, impulse or velocity
  given to a link body acts on the tree; a transform given to a link body is overwritten by the
  joints at the next step.
- **Neighbors.** A link does not collide with its parent link unless
  `ArticulationLinkDef::collide_with_parent` is set. Links that are not parent and child collide by
  the ordinary filter rules.
- **Graph joints.** Each link other than the root also owns one core joint with every axis free to
  its parent's body. It applies no force; it ties the tree together for islands, sleeping and the
  neighbor filter. These joints count in `World::joint_count`. Do not destroy them.
- **Ordinary joints and loops.** Any core joint may attach to a link body. A joint between two links,
  or between a link and another body, closes a loop. Gear, rack, pulley and path joints on links are
  not supported yet.
- **Sleep.** An articulation is one node of its island: all its links sleep and wake together, by
  the ordinary rules. `World::wake_articulation(id)` wakes it.
- **Mass ratios.** Contact and joint rows on a link are sized with the link body's own mass. A link
  much lighter than what rests on it or hangs from it converges slowly; keep ratios moderate, as for
  ordinary bodies.
- **Fast links.** Link bodies use the world's continuous collision like any body. When a link is
  stopped at a time of impact, the whole tree is put back to that point of its step.
- **Scheduling.** A world that holds an articulation solves every island at the base substep rate
  ([solver scheduling](physics-solver-scheduling.md)).
- **Removal has one result.** `World::remove_articulation_link(id, key)`, or `World::destroy_body`
  on a link's body, dissolves the articulation whichever link is named: the other links stay as free
  dynamic bodies with the pose and velocity they have, the graph joints are destroyed and the handle
  goes stale. `World::dissolve_articulation(id)` does the same and keeps every body;
  `World::destroy_articulation(id)` removes the bodies too. To keep part of a tree articulated, build
  a new articulation from the remaining links.
- **Errors.** Calls return `WorldArticulationError`: `Tree` (the links do not form one tree, or a
  value is bad), `Body` and `Joint` (a link's body or graph joint was refused), `LinkNotDynamic`,
  `StaleId` and `UnknownLink`. A refused call changes nothing.

Articulations are saved and hashed in the optional `ARTC` section of world snapshot version 5,
written last and only when the world has ever held an articulation. A world that never held one
keeps its snapshot bytes, its version and its state hash. A world that created and destroyed one
keeps the section, so a stale handle stays refused after a restore. A damaged section is refused
with the `truncated` error, or with `bad_value` and a detail that starts with
`articulation section:`; loading never panics. The fuzz target
[`phys_world_snapshot_articulation`](fuzzing.md#solver-world-rollback-codecs-adr-14405) covers it.

Results do not depend on the worker count: trees are brought up to date on the calling thread in a
fixed order between the solver's stages.

Check it with `cargo test -p regia_phys_core --test articulation_contacts`. The ignored
`bench_ragdoll_trees_against_ordinary_joints` test in that file prints the step time of 100
sixteen-link figures as trees and as bodies on ordinary joints:
`cargo test --release -p regia_phys_core --test articulation_contacts -- --ignored --nocapture --test-threads 1`.
