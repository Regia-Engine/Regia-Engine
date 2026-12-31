# 142 — Physics v2: the deterministic core

Status: proposed; ADR-14144. This page is a delivery contract that grows lane by lane. Sections
marked *as built* describe code in the tree; the rest is the contract for later work.
[Spec 15](15-physics.md) still describes the shipping rapier-backed `regia_physics`; the facade in § 9
moves it onto this core without changing its public API.

## 1. Scope

One physics engine with two modes (§ 2), a collision and query layer shared by both (§§ 4-7), and a
solver of our own (§ 8). The Strict mode is what a lockstep or prediction sim steps; the Fast mode is
the same code run wide for single-player and presentation. Games keep their own rules: the engine
reports contacts and ground, and the game decides what they mean (damage, kill volumes, protection).
Game-owned controllers call the engine's queries and mover but keep their own feel step.

Not in scope: XPBD for rigid bodies or joints (ADR-14144). The existing cloth and soft-body solvers are
unchanged by this spec.

### 1.1 Module map *(as built at integration 1, ADR-14215)*

`regia_phys_core` has one module per concern. A module not built yet is marked *planned*; nothing else
defines a type that a row below owns.

| Module | Holds |
|---|---|
| `det_math`, `float`, `fpu`, `hash`, `math`, `state`, `portable` (`portable::vec`) | modes and the `DetMath` providers, ordered float helpers, the FP environment, `StateHash`, the correctly rounded math functions, `DetState` snapshots, the portable 2D vector helpers |
| `linalg`, `constants` | the one arithmetic type set (`Vec2`, `Vec3`, `Matrix2`, `Mat3`, `Quaternion {v, s}`, `Transform {p, q}`, `Aabb {lower, upper}`) and the one copy of each ported constant; `linalg::sqrt` (`PinnedLibm`'s `DetMath::sqrt`) is the only square root in solver code |
| `types`, `snap`, `arena` | plain-data store structs and the snapshot byte codec: `types::Vec3` is `linalg::Vec3`; the axis-named store matrix and pose are `Basis3` and `BasisPose`, the stored collider volume is `ColliderShape`; the generational slot arena |
| `geom` | shape and static-geometry data: `hull` (the collision-model hull builder), `model` (collision-model codec), `height` (height grid), `terrain` (the height-grid trait), `params`, `shape` (the one `Shape` enum: sphere, capsule, hull, static half-space; a box is a hull). *Planned:* `mesh`, `tri_source`, `compound` |
| `narrow` | pair functions: `vec_math` (free functions over `linalg` types), `hull` (the half-edge runtime hull), `manifold`, `convex`, `distance` (GJK, shape cast, time of impact), `half_space`. *Planned:* `triangle`, `mesh_contact` |
| `contact` | `mod.rs`: the world's contact record `Contact { links.., sim: ContactSim }`; `sim.rs`: `ContactSim`, `Manifold`, `ManifoldPoint`, caches, material mixing and the `[kind A][kind B]` collide table |
| `body`, `world`, `solver`, `graph`, `island` | the Soft Step world: bodies, the step, contact and joint solve, graph coloring, islands and sleep |
| `broad` | the `BroadPhase` trait and the `AllPairs` reference for the rigid-body world. *Planned:* `aabb_tree`, `pairs`, `query` |
| `broadphase`, `spatial`, `crowd`, `debug` | the 2.5D entity broadphase (discs with a floor rule) for crowds and the hookable pipeline (§ 7.1); not the rigid-body broadphase |
| `ccd`, `joint` | continuous collision hooks and joints |
| `sensor`, `event` | solver-world sensor shapes, end-of-step overlap tracking and pipeline-side trigger volumes (`VolumeTracker`); plain-data sensor, contact (begin, end, hit) and body-move event buffers in canonical id order (ADR-14302) |
| `field` | the analytic displacement field (§ 4.3) |
| `debris` | deterministic debris: ballistic closed-form and generic `f32`/`Fixed` stepped tier, Soft Step rigid tier, spawn overlap rule, quantize-on-store and `RGFRAC01` offline fracture pieces (§ 7.2) |

By default `Mode::Fast` steps the same solver as `Mode::Strict`, so the two state hashes agree at every
step; every behavior and golden test checks this.

## 2. Modes *(as built: `regia_phys_core::Mode`)*

| | `Mode::Strict` | `Mode::Fast` |
|---|---|---|
| Use | lockstep, prediction, replays | single-player, presentation, other games |
| Floats | `f32` state; double-precision world positions only where § 8 says | same |
| Fused multiply-add | never: no `mul_add`, and Rust does not contract on its own | canonical contacts use the same non-fused expressions; other Fast kernels may fuse |
| Transcendentals | only through a [`DetMath`](#3-deterministic-math-as-built) provider | provider or std |
| Iteration | entity-id order; never a hash container's order | same order rules for results |
| Contact solver | scalar-canonical rows in bit-identical 4-wide SIMD lanes (SSE2 on `x86_64`, NEON on `aarch64`, scalar fallback elsewhere) and wide hull SAT; special rows retain their graph color (ADR-15358 A2, ADR-15422, ADR-15771) | the same arithmetic in selected SIMD lanes by default; `wide_solver = false` and non-default schedules use individual scalar rows (ADR-15358 A2, ADR-15422) |
| Threads | one thread; never invokes the task executor | `bevy_tasks` for contact stages; joints and hooks serial; thread-count independent |
| FP environment | IEEE default, restored at step entry (§ 3.4) | left alone |
| Result | bit-identical on every supported target, subject to the provider's NaN contract (§ 3.3) | deterministic on one binary |

`Mode::bit_identical_across_targets()` is `true` only for Strict. `Mode::enter_step()` is the first
call of every step: in Strict it runs the floating-point guard and returns its report, in Fast it
returns `None`. The mode-only query does not inspect the math provider; `LibmBare`
retains host-dependent NaN bits even in Strict mode.

Every piece of state a Strict step keeps between ticks implements `Snapshot` and `StateHash` (§ 3.5).

## 3. Deterministic math *(as built)*

### 3.1 Crate

`regia_phys_core` is layer 0a: it depends on `libm` (exact pin), `serde` and `tracing` only, never on
an engine crate, bevy or rapier, so a game's headless sim can link it alone. It holds what used to be
`regia_detsim`'s `float`, `fpu`, `math`, `state` and the word mix of `hash`, moved without a bit
changing; `regia_detsim` re-exports each at its old path. It is a lockstep-closure crate
(`docs/ci/lockstep-closure.toml`): `cargo xtask det-scan` applies the Strict rules to all of it, and
`src/math.rs` is the closure's one `math_module`, the only file allowed to call `libm`.

### 3.2 `DetMath`

```rust
pub trait DetMath {
    fn name(&self) -> &'static str;
    fn sin(&self, x: f32) -> f32;
    fn cos(&self, x: f32) -> f32;
    fn sin_cos(&self, x: f32) -> (f32, f32);
    fn atan2(&self, y: f32, x: f32) -> f32;
    fn acos(&self, x: f32) -> f32;
    fn exp(&self, x: f32) -> f32;
    fn sqrt(&self, x: f32) -> f32 { regia_phys_core::math::sqrt(x) }
    fn sqrt_f64(&self, x: f64) -> f64 { regia_phys_core::math::sqrt_f64(x) }
    fn tan(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::tan(x)) }
    fn asin(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::asin(x)) }
    fn atan(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::atan(x)) }
    fn powf(&self, x: f32, y: f32) -> f32 { canonical_nan(regia_phys_core::math::powf(x, y)) }
    fn exp2(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::exp2(x)) }
    fn exp_m1(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::exp_m1(x)) }
    fn ln(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::ln(x)) }
    fn ln_1p(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::ln_1p(x)) }
    fn log(&self, x: f32, base: f32) -> f32 { canonical_nan(regia_phys_core::math::log(x, base)) }
    fn log2(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::log2(x)) }
    fn log10(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::log10(x)) }
    fn cbrt(&self, x: f32) -> f32 { canonical_nan(regia_phys_core::math::cbrt(x)) }
    fn hypot(&self, x: f32, y: f32) -> f32 { canonical_nan(regia_phys_core::math::hypot(x, y)) }
}

fn canonical_nan(value: f32) -> f32 {
    if value.is_nan() {
        f32::from_bits(regia_phys_core::float::CANONICAL_NAN_BITS)
    } else {
        value
    }
}
```

Methods take `&self` so a world can hold a concrete provider (monomorphized) or a `&dyn DetMath`.
Every method is a pure function of its arguments. `sin_cos` never disagrees with `sin` and `cos`
called alone. The widened methods (`tan`, `asin`, `atan`, `powf`, `exp2`, `exp_m1`, `ln`, `ln_1p`,
`log`, `log2`, `log10`, `cbrt`, `hypot`; ADR-14321) carry default bodies that call pinned `libm`
0.2.16 through `regia_phys_core::math` and fold every NaN result to `float::CANONICAL_NAN_BITS`
(`0x7fc0_0000`, keeping `-0.0` and all non-NaN bits), so `PinnedLibm` and `PortableTrig` compile
unchanged and never return host-dependent NaN bits. `sqrt` and `sqrt_f64` default to the IEEE
square root with canonical NaN (`CANONICAL_NAN_BITS` / `CANONICAL_NAN_BITS_F64`); `sqrt_f64` serves
the named `f64` sites (§ 4.1). A world picks one provider at creation and records its `name()` in
replay headers; two peers with different providers are not in lockstep.

### 3.3 Providers

| Provider | `name()` | What it is | Bits keyed by |
|---|---|---|---|
| `PinnedLibm` (default) | `pinned-libm` | `regia_phys_core::math`: pure-Rust `libm` at an exact version, plus the correctly rounded `atan2` (ADR-8012, ADR-8013, ADR-8876, ADR-11128); every NaN result is the canonical NaN | `PINNED_LIBM_BITS_VERSION` (1: `MATH_BITS_VERSION` 2 with canonical NaN results; ADR-14219) |
| `LibmBare` | `libm-bare` | `math-bits version 0` (ADR-14321): overrides every `DetMath` method with bare pinned `libm` 0.2.16; `atan2` applies `float::canon_zero` to inputs and `float::canonical_f32_bits` to output; every other method (including `sqrt` and `sqrt_f64`) passes `libm`'s NaN bits through untouched | `MATH_BITS_VERSION` 0 compatibility contract (`tests/libm_bare_matches_oracle.rs`) |
| `PortableTrig` | `portable-trig` | `regia_phys_core::portable`: only `+ - * /`, comparisons, `floor` and the IEEE square root for its core trig and exp; inherits the canonical-NaN default bodies for the widened methods | the locked tables in its tests |

`PinnedLibm` stays Regia's default provider and is for sims whose goldens were recorded on
`regia_detsim::math`: they keep every bit.
The one difference is NaN: libm makes the NaN of `sin(±inf)`, `cos(±inf)` and `acos` outside
`[-1, 1]` by arithmetic, so the hardware picks its sign (`0xffc0_0000` on x86-64, `0x7fc0_0000` on
aarch64). `PinnedLibm` (and the default bodies on `DetMath`) returns the canonical NaN (`0x7fc0_0000`)
for every NaN result, as `math::sqrt` and `math::atan2` already do, so no Strict state holds
host-dependent bits. State hashes fold NaNs canonically, so a hash recorded on `regia_detsim::math`
is unchanged.

`LibmBare` is selected explicitly by a game that needs math-bits version 0 compatibility without
forking the deterministic core (ADR-14321). Results are bit-identical across targets for non-NaN
results; a NaN result keeps the host's sign and payload, as math-bits version 0 did. No Regia
golden or Strict acceptance test uses `LibmBare` except the compatibility contract tests.

`PortableTrig`'s `sin`, `cos` and `atan2` keep their locked single-precision bit patterns
(recorded in `docs/provenance.md`): a
non-finite angle gives `sin 0`, `cos 1`, and a non-finite `atan2` input gives `0`. Its `acos` is
`atan2(sqrt((1 - x)(1 + x)), x)` with the canonical NaN outside `[-1, 1]`; its `exp` is a Cody-Waite
reduction with a degree-7 polynomial and an exact power of two built from exponent bits, at most 2 ulp
from the correctly rounded value, `+inf` above `88.72283`, `0` below `-103.97208`.

`PinnedLibm` and `PortableTrig` agree to the accuracy of the portable one (sin and cos within `3e-6`, `atan2` within
`2e-6`, `exp` within `4e-7` relative) but are different bit streams.

Only the providers call `math`: in `regia_phys_core`, a `math::` path outside `math.rs`, `math/` and
the provider file (`det_math.rs`, the `math_provider` key of `docs/ci/lockstep-closure.toml`) is a
`cargo xtask det-scan` finding, rule `math_bypass` (ADR-14219), so a Strict step cannot mix bits from
two providers. Both providers' golden hashes run on every `cargo xtask det-golden` leg.

`portable::vec` holds the plain-arithmetic 3-vector helpers moved physics code calls, on `[f32; 3]`
(ADR-14205): `add`, `sub`, `scale`, `dot` (summed left to right), `cross` (right-handed),
`normalize_or` (one reciprocal of the provider's IEEE square root, `DetMath::sqrt`; the caller's fallback at squared length
`<= 1e-12` or when it is not finite), `toward_zero` (stops at zero; a zero result is always `+0.0`) and
`finite_or_zero`. Each is one exactly rounded IEEE step per component, so the bits match on every
target. `regia_core::math::Rng::from_parts`/`to_parts` store and restore a generator as its
`(state, inc)` words.

### 3.4 Floating-point environment

The Strict guard is `fpu::ensure_default_fp_env()`: round to nearest, no flush-to-zero, no
denormals-are-zero on x86-64 (MXCSR) and aarch64 (FPCR). It returns an `FpEnvReport` of what it found
so a host can log foreign code that changed the environment. Targets without a readable environment
report `supported: false`.

### 3.5 Snapshot and state hash

- `Snapshot` is the `DetState` codec: raw little-endian bits, no canonicalization, so a restored state
  steps exactly like the original. The frame header carries a magic, the frame version, a type tag,
  the state version, the tick and the body length.
- `StateHash` folds a value into the desync hash's `Mix` in declaration order. Floats go through the
  canonical rule (`-0.0` folds to `+0.0`, every NaN to `0x7fc0_0000`), integers fold as `u64` words,
  slices and `Vec`s fold their length first, fixed arrays do not, `Option` folds a `0`/`1` tag.
  `state_hash()` seeds the mix with `STATE_HASH_TAG` (`RGPHYS01`); a change to what it folds bumps the
  tag for shared primitive folding or mixer changes. Versioned `DetState` field schemas instead
  bump their own `STATE_VERSION`; compare their hashes only within the same `(STATE_TAG,
  STATE_VERSION)` namespace (ADR-14405). Implementations never iterate a hash container.

### 3.6 Goldens

Each provider has a locked golden: a hash of its outputs over a fixed input sweep, checked on x86-64
and on aarch64. The golden test lives in `crates/regia_phys_core/tests/`. A provider whose golden
moves is a different provider: it gets a new name, and the old one stays.

`tests/portable_kat.rs` holds known-answer tables (64+ entries each, computed independently in IEEE
single precision) for `sin_cos_small`, `sin_cos_elevation`, `sin_cos_angle` and `exp_neg`, and
`tests/portable_golden.rs` locks one word per `portable` helper group. That golden folds a NaN result
as the canonical NaN: the sign of a NaN made by arithmetic (`inf - inf`) is the hardware's. Moved functions also have differential oracle tests against verbatim test-only copies of their source
(`tests/oracle_portable.rs`; `tests/libm_bare_matches_oracle.rs` with `tests/oracle/libm_bare.rs`,
which checks all 21 `LibmBare` methods plus `float::{canon_zero, canonical_f32_bits, fmin, fmax,
fclamp, total_cmp}` on 100,000 seeded inputs per function plus edges and pins a canonicalized
cross-target hash).

### 3.9 Broadphase and world queries *(as built: `aabb_tree`, `pairs`, `query::world`; ADR-14235)*

- **Tree.** `AabbTree` is an incremental dynamic AABB tree (surface-area insertion with rotations, moved
  flags, refit, partial and full rebuild). Its layout depends on insertion and move order and is never
  state.
- **Pairs.** `BroadPhasePairs` keeps three trees (static, kinematic, dynamic) of fat boxes keyed by a `u32`
  proxy id. Ids are dense (`0..n`) and never above `MAX_PROXY_ID`: `create_proxy` refuses a higher id with
  `ProxyError::IdTooLarge`, because the record table spans every id up to the highest one and every save and
  state hash walks it. `update_pairs` returns the new pairs sorted by key; `end_disjoint_pairs` and
  `destroy_proxy` return the ended pairs sorted by key. After both, the pair set is exactly the overlapping
  pairs that pass the `PairFilter`, belong to two bodies and have at least one dynamic member, whatever the
  layout.
- **State.** Proxies (fat box, kind, filter, body, pending mark) and the pair set are `Snapshot` state and
  fold into `StateHash` in ascending id and key order. A load rebuilds the trees with the proxies in
  ascending id.
- **Adapter.** `TreeBroadPhase` implements `BroadPhase` and returns the same pairs as `AllPairs`.
- **Queries.** Overlaps return ids ascending; all-hit casts return hits by (fraction, id); a closest cast
  returns the lowest (fraction, id), and a tie at equal fraction goes to the lower id; `closest_point`
  returns the lowest distance, ties to the lower id. Per-shape tests come through the `ShapeLookup` trait.
  Queries read the trees: refit (or update pairs) after moves and before querying.
- **Goldens.** `pair_sequence_golden` hashes the begin and end sequence of a mixed scene over 1,000 steps
  and is checked on x86-64 and aarch64.

## 4. World geometry *(contract)*

Shapes: sphere, capsule, box, convex hull, heightfield (the engine grid and a sim-grid mode, holes,
extra floor layers), static triangle mesh for tunnels, caves and buildings, compounds; a deterministic
bounding-volume hierarchy. `regia_world_geom` merges into this layer (its own ADR).

### 4.1 Convex hulls and the collision model *(as built, ADR-14206)*

`regia_phys_core::geom` builds convex hulls and multi-part collision models from point sets. These are
the authoring and file form of convex parts; the runtime convex shape is the solver's half-edge hull (§ 8),
built from a `ConvexPart` by one deterministic conversion (a later change).

- `greedy_hull(points, max_vertices, tolerance)` is a greedy `f64` Quickhull: it starts from the
  extreme points, repeatedly adds the point farthest outside the current hull, and stops at the vertex
  budget or once no point lies more than `tolerance` outside. It returns the hull and the largest
  outside distance left. `f64` is one of ADR-14145's named `f64` sites; the result is rounded to `f32`
  once, when a part is stored.
- `HullParams { max_vertices, tolerance, flat_thickness }` (default 64, 0, 0.05 m; engine-neutral)
  drives `ConvexPart::from_points`. Points are sorted by bits and deduplicated first, so input order
  never changes the result. A part whose points all lie in one plane is thickened into a slab of
  `flat_thickness`; fewer than four distinct points, or a line, give no part.
- `ConvexPart` holds the vertices, outward unit face planes, wireframe edges and a bounding sphere.
  `CollisionModel` holds one or more parts plus a sphere and a box over all of them, and its codec is
  the frozen `collision-model` format (`docs/formats/collision-model.md`, magic `RGCOLM01`).
  `CollisionModel::fingerprint` is the FNV-1a 64-bit hash of the encoded bytes, which two machines
  compare to prove they built the same shapes.
- Named issue: extrema go through `det_min`/`det_max`, which give `+0.0` where a std `min`/`max`
  may give either zero sign, so a zero box corner, centre, plane offset or outside distance is always
  `+0.0` and the encoded bytes follow it.

The goldens are in `crates/regia_phys_core/tests/geom_golden.rs` (§ 3.6 rules): the encoded bytes of
fixed models and the `f64` hull, locked on x86-64 and on aarch64. A differential test
(`tests/oracle_partner_hull.rs`) holds 12,000 seeded clouds bit for bit against an independent
restatement of the hull and model builders, so a caller that passes the same params gets the same shapes.

### 4.2 Height grid *(as built: `regia_phys_core::geom::height`, ADR-14207)*

- `HeightGrid` holds `cols x rows` f32 samples placed by a `GridFrame`: `origin`, `spacing`,
  `mirror_x` (columns run against world x), `height_scale` (applied to every sample), and the
  `GridConvention` (`SpanNMinus1`: `n` samples span `n - 1` cells; `SpanN`: they span `n`).
- `HeightInterp::Bilinear`; `TwoTriangle { diagonal, tie, form }` with `Diagonal::{Rising, Falling,
  CheckerRising, CheckerFalling}`, `DiagonalTie::{First, Second}` and `TriangleForm::{Barycentric,
  Corner}`; or `Custom(CustomInterp)`, a game's own height and slope functions. Triangle cells count
  along world +x, so `mirror_x` only reorders which stored sample sits at a corner. The rustdoc gives
  each form's exact operation order.
- `gradient` uses the owning triangle's slope on two-triangle grids, the supplied gradient function
  on custom grids, and central differences at `x ± spacing` and `z ± spacing` on bilinear grids.
  `footprint_gradient` is the slope of the uniform cubic B-spline over the 4 x 4 samples around the
  point, so it is continuous across cell edges. `normal(gradient)` is the unit up-facing normal.
- `Peaks` keeps the highest sample of each tile. `peak_between` bounds the ground under a segment and
  `above_run` is true when a ray march can skip a run of cells; `PeakBound { tile_cells, pad_cells,
  relative, absolute }` sets the tile size, padding and margin (`PeakBound::REGIA`: 8, 0, `1e-5`,
  `1e-6`). A custom interpolation that is not `within_cell` gets no bound.
- `geom::TerrainHeight` (`height`, `base_height`, `gradient`, `above_run`, `displaced`) is the one
  terrain query. `HeightGrid`, `DisplacedGrid` (a grid plus a displacement field) and
  `regia_world_geom::ground::GroundLattice` implement it.

### 4.3 Displacement field *(as built: `regia_phys_core::field`, ADR-14207)*

- `DisplacementField::new(tick, tick_hz, waves)` sums its `DisplacementWave`s in creation order.
  A wave with a `dir` is a front travelling at `speed` for `life` seconds; one without is a ring of
  `radius`. Each wave rises over `ramp_up`, holds, and falls over `ramp_down` toward `max_height`, and a
  ring's crest is `half_width` either side of its radius.
- The cross-section is the wave's `WaveProfile`: `Bell` `(1 - u²)²`, `RaisedCosine`
  `0.5 + 0.5 cos(π u)`, `CosineSquared` `cos²(π u / 2)`, or `Custom(ProfileFn)`. `FrontCut::{ByProfile,
  Cut, Round}` decides whether a front is cut behind its start and faded in over `start_fade` metres.
- `displacement`, `displacement_at(x, z, tick)`, `rise_rate` and `gradient(x, z, step)` read the sum.
  A CSR grid index over each wave's reach box answers with the same bits as the unindexed sum.
- `GradientNoise1d { perm, gradients, fade, amplitude }` is f64 1-D gradient noise over a permutation
  of any length, with `LatticeGradients::{Linear, Table}` and `NoiseFade::{Linear, Cubic, Quintic}`;
  `Noise1d` is the trait for any other noise. `gradient_noise_1d(x, &perm)` is Regia's default.
- `DisplacementWave::default()` displaces nothing; a game supplies its own keys.

### 4.3 Static triangle set, spatial index and mesh ground *(as built: `regia_phys_core::geom::{tri_index, tris, poly2}`, ADR-14295)*

- `geom::tri_index::TriIndex` (`query_box`, `query_column`, `any_in_box`) is the spatial index seam over
  a triangle store returning dense `u32` candidate ids. Each implementation pins its own deterministic
  visit order (ascending triangle id for `StaticTriSet`, tree traversal order for a BVH); two indexes over
  the same triangle list return the same candidate set for the same query when compared as sorted sets.
- `geom::tris::StaticTriSet` indexes world triangles (`TriRole::{Floor, Wall, Ceiling}`) and even-odd
  terrain hole polygons into a uniform XZ CSR grid, refusing non-finite coordinates, invalid parameters
  and hostile triangle/cell/reference counts (`SurfaceLimits`) before allocation. It exposes a 64-bit
  FNV-1a base fingerprint, `merged_with_holes`, `same_query_grid`, `complete_query_grid`, `changed_bounds`,
  `footprints`, `in_hole`, `within`, `any_within`, `highest_floor`, `standing_floor`, `overhead`,
  `segment_hit`, `floors_at`, `roof_near` and `wall_near`, plus `_with` variants over any `TriIndex` that
  resolve ties by smallest triangle id so results are independent of index traversal order.
- `geom::tris::height_on_tri` is the shared barycentric height-on-triangle helper.
- `geom::tris::MeshGroundSet` stores per-class local floor and wall triangles (hard-capped by
  `MeshGroundParams`, sorted ASCII case-insensitively, FNV-1a fingerprinted) and places them into world
  space by an explicit translation and 3x3 basis (`place`, `place_batch`, `extend_placement_key`,
  `outward_ny`, `area2`), flipping outward wall winding on negative-determinant bases.
- `geom::poly2` provides stack-allocated `SlabPolygon`, `clip_slab`, `polygon_contains`,
  `polygon_contains_xz`, `closest_xz`, `ride_axis`, `orient`, `point_segment_distance`,
  `segment_distance` and `segment_polygon_distance`.
- `LayeredGroundParams` and `MeshGroundParams` provide neutral Regia defaults; `StaticTriSet`,
  `MeshGroundSet` and `GroundHit` implement `StateHash` and `Snapshot` (`DetState`), rebuilding derived
  CSR indexes on load and excluding them from `StateHash`.
- As refined by ADR-14355: an axis that needs more than `SurfaceLimits::max_axis_cells` cells is
  refused (`SurfacesError::TooManyAxisCells`), never clamped, so the grid always covers every
  triangle. `SurfaceLimits::max_holes` and `max_hole_vertices` cap hole memory at build, merge and
  restore, checked before any buffer is allocated. A triangle whose finite vertices have no finite
  face normal is refused (`SurfacesError::NormalOverflow`). Every column query, direct or `_with`,
  gathers the square of half-width `StaticTriSet::slack_margin()` (`3 * edge_slack` times the largest
  XZ extent plus a rounding allowance) and then applies one narrow phase, so an answer depends on
  neither the index nor the cell size. `StateHash` folds every parameter except the cell size.
  `StaticTriSet` snapshots are version 2.

### 4.4 World geometry unification, layered terrain and displacement hook *(as built, ADR-14309)*

- **One shape enum and model conversion**: `geom::shape::Shape` is the sole runtime shape enum
  (`Sphere`, `Capsule`, `Hull`, `HalfSpace`, `Mesh`, `HeightField`, `Compound`; box is a hull).
  `Hull::from_convex_part`, `TryFrom<&ConvexPart>`, `Shape::from_convex_part`, and
  `Shape::from_collision_model` convert authored `ConvexPart`s and multi-part `CollisionModel`s into
  solver shapes deterministically. `Shape`, `Compound`, `HeightGrid`, `HeightPatch`, `LayeredTerrain`,
  `DisplacementWave`, `DisplacementField`, `HeightDeltaEdit`, and `HeightDeltaField` implement
  `Snapshot` (`DetState`) and `StateHash`, rebuilding derived BVH and CSR indexes on restore without
  hashing derived caches.
- **Unified `TriIndex` and `TriangleSource` id space**: `geom::mesh::{MeshData, Mesh}` implement
  `TriIndex` in BVH DFS traversal order; `geom::mesh::BvhTriIndex` indexes any external triangle slice
  preserving original `u32` ids `0..len` unchanged. `geom::tris::StaticTriSet` implements
  `TriangleSource` directly (CSR grid) and via `IndexedTriSource<'a, I: TriIndex>`
  (`as_triangle_source_with`). Two indexes over the same triangle list return identical sorted
  candidate sets for the same query.
- **Widened `HeightGrid` and parameterized `LayeredTerrain`**: the single `HeightGrid` type supports
  both `GridConvention::SpanNMinus1` and `GridConvention::SpanN`, `HeightInterp::{Bilinear,
  BilinearDiff, TwoTriangle, Custom}`, `EdgeRule::{Clamp, NoneOutside, Wrap, Custom}`,
  `PatchRule::{MinWithGrid, MaxWithGrid, Replace, Add, Custom}`, `HeightPatch`/`HeightPatchView`, and
  per-cell hole/shaft masks (`CELL_SOLID`, `CELL_HOLE`, `CELL_SHAFT`). Custom hooks (`CustomInterp`,
  `EdgeRuleFn`, `PatchCombineFn`) carry stable caller-chosen `u64` keys (derivable from names via
  `custom_hook_key`), fold their keys (and `CustomInterp::within_cell`) into `StateHash`, write
  their keys in v3 snapshots, and restore through `HeightHookResolver` / `HeightGridHooks` via
  `load_with_hooks` and `restore_with_hooks` with v2 migration via `upgrade_height_grid_snapshot`
  (ADR-15910). `geom::terrain::LayeredTerrain` combines a base `HeightGrid` with extra
  floor/wall/ceiling layers and polygon holes in a `StaticTriSet`, exposing `floors_at`,
  `standing_floor`, `highest_floor`, `overhead`, `in_hole`, `TerrainHeight`, and `TriangleSource`
  in one ascending id space.
- **`regia_world_geom` bridge**: `TerrainPatch`, `TerrainSampler`, `TunnelCollisionMesh`,
  `GroundLattice`, and `WorldGeom` delegate sampling to `regia_phys_core::geom::height` and implement
  `TerrainHeight`, `TriIndex`, and `TriangleSource` with all existing tests and goldens unchanged.
- **Stage 0 displacement hook**: `field::HeightDeltaField` stores lazy integer-millimetre vertex deltas
  plus analytic `DisplacementWave`s, accepting `HeightDeltaEdit::{VertexDeltas, VertexSet, Crater,
  Raise, Quake}` and custom `HeightDeltaHook` implementations and returning a strictly ascending
  `DirtyCell` list. `HeightField` reads the displaced surface in collision and `height_at`.
  `World::step` runs Stage 0 (**Displace**) before pairs and narrowphase: applying queued edits
  (`World::queue_displacement_edit`) in queue order, advancing attached waves to `step_count + 1`,
  refreshing bounds, invalidating contact recycling and mesh caches on touched height fields, waking
  sleeping non-static bodies whose fat boxes overlap dirty-cell wake boxes in ascending `BodyId` order,
  and publishing `World::last_dirty_cells` (`World::apply_displacement_hook` runs the same update
  immediately for external hooks).

## 5. Queries *(contract)*

Ray, shape cast and closest point; one multi-level "floor under XZ at Y" query that every floor
lookup uses; hits always returned in a deterministic order.

### 5.1 Layered floor queries, terrain ray marching and segment grid *(as built: `regia_phys_core::query::{floor, layered, terrain_ray, segment_grid}`, ADR-14301)*

- `query::floor::FloorQuery` (`floor_under`, `raw_ground`, `floor_with_rule`, `nearest_floor`,
  `rest_floor`, `ceiling_over`, `layer_of_point`) is the shared multi-level floor contract returning
  one `FloorSample { y, normal, kind, layer, hit_id, rule }`. `GroundRule::{RawGrid, Layered}`
  (default `Layered`) lets landing-type callers choose between raw heightfield reads and full
  layered floor resolution.
- `query::layered::LayeredGround` combines any `TerrainHeight` surface (heightfield with optional
  displacement via `TerrainHeight::displaced` and `TerrainHeight::footprint_gradient`) with an
  optional `StaticTriSet`, reached through the CSR grid by default or through any `TriIndex` via
  `LayeredGround::with_index` (order-independent via smallest-triangle-id tie-breaking). It
  implements `FloorQuery` and provides `floor_hit`, `floor`, `terrain_after_motion`,
  `floor_after_motion`, `floor_and_tilt`, `floor_and_tilt_after_motion`, `ride_gradient`,
  `solid_entry`, `terrain_ray`, `view_span`, `ground_below` and `combine_fingerprints`.
- `query::terrain_ray` provides `RayMarchParams` (neutral `REGIA` defaults), analytic
  `sphere_entry`, `terrain_entry` (step-and-bisect march over `TerrainHeight` with conservative
  `above_run` peak skipping), `terrain_ray_height`, and `ShapeEntry` / `EntrySphere` / `shape_entry`.
- `query::segment_grid` provides `SegmentGridParams` (neutral `REGIA` defaults), `SegmentGridItem`,
  `SegmentGrid` and `SegmentGridPhase`: uniform XZ bucketing with ascending deduplicated slot
  output and caller-owned `&mut Vec<u32>` scratch (no interior mutex; derived index, never hashed
  or serialized).
- Every query method takes `&self`, mutates no saved state and gives identical results at any
  worker count. `query/mod.rs` holds only `pub mod` lines so body-tree queries merge cleanly.

### 5.2 Unified queries, canonical hit order and parameterized `floor_under` *(as built: `regia_phys_core::query::{unified, floor, layered}`, `regia_world_geom`, ADR-14315)*

- `query::unified::UnifiedQueryWorld<'a, S: StaticQueryBackend, B: BodyQueryBackend>` merges ray,
  shape cast, overlap and closest-point queries across static world geometry (`StaticScene` over
  placed `Shape`s and `TriangleSource` stores) and bodies (`BodyQueryBackend`, backed by
  `BruteForceBodyBackend` / `SliceBodyBackend`; the broadphase-tree adapter lands at integration 2).
- **Canonical total hit order (`QueryHit::cmp_order`):** hits always sort by (1) `det_cmp(fraction)`
  ascending (`-0.0 == +0.0`, canonical `NaN` last; `0.0` for overlaps; Euclidean distance for
  closest point), (2) `HitSource::Static` strictly before `HitSource::Body`, (3) `stable_id: u64`
  ascending, (4) `feature_id: u32` ascending. Coplanar static surfaces and bodies resting on
  terrain resolve identically across x86-64, aarch64, `Mode::Strict`, `Mode::Fast` and worker
  counts.
- **Parameterized `floor_under` rule family (`FloorUnderParams` / `FloorUnderRule`):** widens
  `FloorSample` in place (`FloorKind::Body`, `FloorHitId::Body(u64)`,
  `FloorRule::{BodyInReach, NearestBand, HeadroomFit, CustomHook}`) and parameterizes
  `LayeredGround` by `FloorLayerMode::{HighestBelow, Nearest, HighestWithHeadroom { min_headroom }}`,
  vertical search band (`search_above`, `search_below`), `FloorHolePolicy::{SuppressTerrain,
  IgnoreHoles, HardVoid}`, `FloorTiePolicy::{SurfaceBeforeTerrain, TerrainBeforeSurface}`,
  `FloorBodyPolicy::{Exclude, Include { .. }}`, `allow_lost_depth_recovery`, and an escape-hatch
  `FloorUnderHook`. `FloorUnderRule::REGIA` preserves the existing fast path bit for bit.
- **`regia_world_geom` integration:** `CompatFloorQuery`, `OnFootFloorQuery` and `WorldGeomFloor`
  (feature `stage_b`, zero heap allocation) implement `FloorQuery` and back `compat::ground`,
  `compat::state::TunnelsState`, `compat::hover_ground`, `compat::onfoot` and `WorldGeom` ground
  queries with all Stage A and Stage B goldens unchanged.
- **Purity and goldens:** `tests/unified_queries.rs` runs 1,000 mixed queries between simulation
  steps and verifies unchanged `World::state_hash` and `Snapshot` bytes, identical post-query steps,
  `Mode::Strict == Mode::Fast`, and 1/2/4/8 worker invariance. `tests/phys_unified_queries_golden.rs`
  locks Strict/Fast golden words verified identical on x86-64 Linux and aarch64 (`qemu-aarch64`).

### 5.3 Query rules: explicit free fall, every roof, the empty set and bounded march parameters *(as built: `regia_phys_core::query::{layered, terrain_ray, segment_grid}`, ADR-14370)*

- `query::layered::LayeredPolicy` (`StateHash` + `Snapshot`) holds the rule choices of `LayeredGround`:
  `FreeFallParams { drop, decision }` with `FreeFallDecision::{Selection, AtOrBelow { threshold }, StrictlyBelow
  { threshold }}`, `view_span_free_fall`, `EmptySetRule::{TerrainOnly, Layered}`,
  `RoofCountRule::{AllRoofs, NearestRoofOnly}` and `TerrainRoofReach::{AnyHeight, WithinOverheadReach}`, set with
  `LayeredGround::with_policy`. `LayeredPolicy::REGIA` decides free fall by the floor selection's own result (a
  real floor far below the query point is still a floor), counts every roof triangle within the overhead reach,
  and lets a static set without triangles or holes answer exactly like no set.
- `query::terrain_ray::RayMarchParams` stores `peak_run` as `u32` and takes `min_dir_len2`, the squared-length
  cutoff of ray normalization (default `1e-12`); its snapshot version is 2. `terrain_entry` and the layered solid
  entry share one step-and-bisect march whose run indices cannot overflow.
- `query::segment_grid::SegmentGrid::query` returns `None` for a non-finite segment or `pad`, before the
  NaN-ignoring min/max, so the caller takes its full scan.
- The rustdoc of `LayeredGround` and `RayMarchParams` writes the exact `f32` operation order of every query, so a
  game can compute its parameter values in closed form from its own numbers.

## 6. Mover and character controller *(contract)*

A swept collide-and-slide mover that never teleports. A character controller on it: step up and step
down, slope limit, ledge drop, air control, multi-level floors. Generic hover and character models take
their parameters from the game.

### 6.1 Swept collide-and-slide mover *(as built: `regia_phys_core::motion::{swept_slide, mover_world, plane_solver, limits}`, ADR-14551)*

- `SweptSlide` moves a `MoverShape` (sphere, capsule, rounded hull) from a position toward a target. Per
  pass: `MoverWorld::collide` at the current position (every piece within `LINEAR_SLOP`, in query
  order), one plane per contact through the `PlaneRule`, plus the ceiling and bounds planes of
  `MoveLimits`; `solve_planes(target - position)`; a guard fraction so no raw plane ends deeper than the
  skin; `MoverWorld::cast` along the guarded translation; advance to the hit fraction. The loop stops when
  an advance is shorter than `stop_distance` or after `move_iterations` passes. The velocity is clipped
  against the pushing planes in each plane's body frame. `MoveLimits::clamp_move` runs last.
- `PlaneRule::LevelWalls` (default) replaces a steep upward normal `n` (`0 <= n.y < wall_normal_y`) with
  `normalize(n.x, slide_rise, n.z)` and scales its depth by `1 / (n . n')`; `Raw` keeps planes as they
  are; `Hook` calls a fn per plane.
- Defaults (`SweptSlideParams::REGIA`): 5 passes, 20 solver iterations, skin `2 * LINEAR_SLOP`, tolerance
  `LINEAR_SLOP`, stop distance 0.01 m, no push limit, `TerrainWallParams::REGIA`, `LevelWalls`, no limits.
- `Obstacle` bodies are swept at their start-of-tick pose; `Push` bodies are not swept.
- Bar: over 10,000 random moves in a corridor scene a capsule never ends deeper than the skin in static
  geometry and never ends past the first hit on its own path; a 600-step walk has the same strict hash in
  `Mode::Fast` and on x86-64 and aarch64.

### 6.2 Character controller family *(as built: `regia_phys_core::character`, ADR-14777)*

- `CharacterStep<W>` is the family trait (`Params`, `State`, `Input`, `Report`, `step`). `CapsuleStep` is
  the default member; `regia_detsim::walker::WalkerStep` is the deterministic walker as a member, its
  arithmetic and goldens unchanged.
- `CapsuleStep` per tick: guards; ground at the start (probe below the feet, most upward normal, then the
  `FloorQuery`); platform velocity at the contact point and the weight as a load; velocity (walkable
  approach, `AirRule`, jetpack and `AirlessThrust`, gravity); the move through `SweptSlide`; step up only
  against a non-walkable wall ahead (up, forward, a straight cast down; kept when it lands walkable, made
  more progress and rose no more than `step_up`; an edge landing too steep to stand on is retried once
  reaching `step_forward_retry` past the blocked point); stick to the floor by `step_down`; floor-query clamp; ground at the end.
- Defaults (`CapsuleParams::REGIA`): radius 0.3 m, half height 0.6 m, walkable normal y 0.5, step up and
  down 0.3 m, step-up retry 0.15 m, probe 0.02 m, ground acceleration 40 m/s², air share 0.3, gravity -9.81 m/s², mass 80 kg.
- Moving bodies follow `MoverRole`: an `Obstacle` carries the character by its start-of-tick linear
  velocity at the contact point and takes the weight as a force there; no angular carry.
- Bar: 8 re-simulated ticks of 64 characters in under 1 ms on the desktop with zero allocations; a
  course golden on x86-64 and aarch64.

### 6.3 Typed hover integration *(as built: `hover`, ADR-15417)*

`hover::step_hover(state, input, ground, params, rules)` dispatches by typed `HoverIntegrator`.
`HoverRules::AxisSpringLaw` uses saved `HoverState` (including a `BasisPose`), `HoverInput`,
neutral `HoverClass` settings and the `HoverParams` coefficient family. `HoverRules::DetsimLaw`
retains the existing deterministic simulation law through its owning crate's adapter; its state,
input and arithmetic are not converted. A rule/type mismatch is rejected before mutation.

`HoverGround` extends `FloorQuery` with exact contact, ride and tilt gradients, post-motion support
carry, floor-rise velocity and moving-floor gradient hooks. The integrator reads no grid cells;
terrain walls use `motion::TerrainWallParams`. The step reports ground closing speeds and
non-finite recovery, leaving damage and solver-body obstacle response to the host. Rustdoc records
the exact primitive operation orders and the integration sequence. All persistent state is saved
and hashed; ground-query scratch is neither. Existing deterministic-law defaults and goldens are
unchanged. No frozen content format changes.


### 6.1 Parameterized character-step family *(as built: `character`, ADR-15415)*

`CharacterStep<C>` shares a tick interface with associated state/input/report types; the new
floor-following family, the existing detsim walker and the framework lockstep component retain
their own state and arithmetic. `StepTick` carries duration, mode and `DetMath`. Custom policies
implement the trait under the same Strict rules.

`character::walker` uses feet coordinates and takes `FloorQuery`, parameterized kick/drift or
semi-implicit integration, posture dimensions, speed/acceleration factors, size and slope rules,
step/snap distances, gravity, jump and clamp/wrap policies. Rustdoc records exact f32 operation
order. Current support is queried separately from destination step-up reach; boundary mapping
precedes destination sampling. Solver-body samples cannot become support. `WalkerMotion` is the
host sweep seam for walls and bodies; it applies no pushes. The floor-only convenience step does
not perform a body sweep. A failed step is transactional.

`LandingImpact { speed, normal }` is an event for the host's effects or damage policy. Saved family
state/settings and detsim walker state implement `DetState` and `StateHash`. Seat helpers use
`BasisPose` and the common arithmetic types. The existing read-only `detsim.walker_simulate`
accepts a `family` object for stateless probes; [the agent guide](../../book/agents/character-family.md)
describes commands, bounds, scenarios and stable error codes. Existing walker calls remain unchanged.


## 7. Contacts, history and broadphase *(contract)*

Contact events carrying closing speed and both bodies, in a fixed order; deterministic rigid chunks and
debris; hit history for lag compensation without the ECS; a CPU mirror of the displacement field;
correction smoothing; a broadphase that keeps 900 entities under 5 ms per tick at p99; contact
response that never adds energy.

### 7.1 Broadphase *(implemented, ADR-14209)*

The lockstep disc broadphase, in `regia_phys_core::broadphase` (`regia_detsim` re-exports it at its old
path), with the range and nearest index in `regia_phys_core::spatial`. The solver's own pair finder for its box
proxies (`regia_phys_core::broad::BroadPhase`) is a separate batch contract.

- **Ordered pairs.** The `Broadphase` trait visits every touching pair `(a, b)`, `a < b`, in ascending order,
  each pair tested after every earlier push, the same as the all-pairs loop. `AllPairs` is that loop;
  `DetBroadphase` (a uniform grid with height bands, plus outlier, large and non-finite lists) gives the same
  pairs and the same bits.
- **Grids are caches.** No grid or index state enters a `Snapshot` or a `StateHash`; a restored world starts with
  an empty grid and steps to the same bits.
- **Budget.** `regia_phys_core::crowd::MixedCrowd` is the 900-body mixed fixture (40 players, infantry, vehicles,
  a deck and a tunnel band, buildings, a parked pool outside the bounds). Its whole Strict step must stay under
  5 ms at p99 on the min-spec laptop (`cargo run --release -p regia_phys_core --example broadphase_scale`).
  Its state hash is a Strict golden on every target.

### 7.2 Deterministic debris *(as built: `regia_phys_core::debris`, ADR-14320)*

Two tiers sit behind `DebrisSystem`, with no second rigid-body solver:

- **Ballistic tier (`ChunkCollide::GroundClampOnly`).**
  - Closed-form flight, bounce and rest (`eval_closed_form`, `ClosedFormChunk`) parameterized by
    `BallisticParams` (gravity, restitution, tangential/angular damping, rest speed, drag, max
    bounces, lifetime, `BounceRule::{ElasticRest, StopOnFirstHit, NoBounce, Custom(BounceHook)}`),
    with engine-neutral `REGIA` defaults and exact operation order in rustdoc.
  - One stepped integrator `step_chunk<S: PoseScalar>` generic over `F32Scalar` (Strict `f32`) and
    `FixedScalar` (integer mm, mrad, Q10 velocity per tick, gravity rounded once per step),
    settling against `DebrisFloor::rest_floor` and re-settling on dirty height-grid cells
    (`notify_dirty_cells`). `regia_detsim::ballistic::step_debris` delegates to
    `step_ballistic_velocity` with its drag parameter set, keeping every existing golden unchanged.
- **Rigid tier (`ChunkCollide::Full`).**
  - Debris chunks are ordinary dynamic bodies in the Soft Step `World` (convex hulls, sleeping,
    `continuous` bullet flag for small/fast chunks) with `max_chunks`, `default_lifetime` and
    `RemovalOrder::OldestThenId`.
  - A spawn-time narrowphase overlap query against every static body in ascending `BodyId` order
    (`SpawnOverlapRule::{Drop, RelocateOrDrop}`) guarantees no chunk is created inside static
    geometry.
  - Optional post-step quantize-on-store (`QuantizeGrid`, e.g. `mm_mrad_q10(60.0)`) rounds awake
    chunk poses and velocities onto an integer grid without waking resting piles.
- **Offline fracture pieces (`fracture-pieces` v1, magic `RGFRAC01`).** Plain convex-hull vertex
  clouds, local poses, `PieceMass::{Mass, Density}` and material fields cut by an offline fracture
  tool and converted deterministically into runtime half-edge hulls; no runtime fracturing.
- **State and hash.** `DebrisSystem` (chunk records, ages, removal queue, quantized poses, `World`)
  implements `DetState` and `StateHash`, and `Mode::Strict` and `Mode::Fast` hash alike at every
  step.

### 7.2a Debris boundary semantics (ADR-14425)

At zero gravity an analytical arc uses linear floor impact time. Non-rebounding responses advance
remaining supported horizontal motion without further zero-time contacts. Each analytical arc assumes
a horizontal support plane; the stepped member handles varying floor heights. Fixed flight applies
quadratic drag after integer gravity, converting to m/s and rounding the result back to Q10.
Dirty cells count world cells from the low grid corner, regardless of sample storage mirroring, and
include both neighbors at shared boundaries. Snapshot queues must match the live ordered chunk set.
The agent session binds its timestep at creation/reset and refuses unrepresentable `f32` parameters.
An overflowing analytical or stepped advance retains the initial finite state; computed invalid impact
coordinates never reach floor callbacks.


### 7.3 State containers and hit history *(as built, ADR-14330, ADR-14422)*

`regia_phys_core::{container, history, smoothing, digest}` are re-exported by `regia_detsim`.
A tick container uses `RGSC` v1 framing with unique versioned sections, raw float payloads and a
checksum. Failed or abandoned replacements retain the previous complete save; warm equal-sized
writes reuse one allocation with room for both old and staged bytes. `GameBuffer::write` keeps the
previous bytes on error. Unknown versions return `bad_version`; these runtime snapshots belong to
the same simulation build and are not project-content migrations.

`HitHistory` saves only on request, orders entries by id, evicts its oldest tick deterministically
and rewinds at or after a replaced tick. Pose coordinates and volume sizes are bounded to `1e9`;
rotation squared length is within `1e-3` of one. This keeps ray arithmetic below overflow. Invalid
public time fractions return `bad_time`; invalid public ray fields return no hit. The network
adapter applies the same part validation. The smoother remains presentation-only, and the optional
world digest stays separate from `StateHash`. The guide is `agent.guide {topic: "phys-state-container"}`.
Schema hashes and corpus fixtures guard both the container and framed hit-history layouts; direct
payload fuzzing also exercises their parsers without checksum rejection masking malformed fields.

## 8. Solver *(contract)*

Soft-step substepping (stiffness in Hz plus a damping ratio, warm start, relax pass), persistent
islands and graph coloring, contact recycling and SAT manifolds, speculative contacts plus
time-of-impact sweeps, double-precision world positions; the full joint set with swing-twist and
six-DOF limits, motors and drives; ragdolls; wheeled and tracked vehicles with a brush tire model and a
friction ellipse; constraint priority, per-group substeps and post-projection. Parts ported from
permissive sources carry their attribution in `docs/ported-sources.toml`.

The stepping entry point selects the linear speed policy for the tick. `World::step` applies
`WorldDef::max_linear_speed` to all bodies. `World::step_without_bullet_speed_cap` skips the linear
clamp for bodies marked `BodyDef::is_bullet`. The 3D facade uses this entry point when stepping
the Regia backend. Angular speed limits and collision sweeps still apply. Replay must use the
same entry point as the recorded tick.

### 8.1 Kinematic bodies *(as built: `BodyType::Kinematic`, ADR-14241)*

A kinematic body has zero inverse mass and inertia. It keeps the velocities it is given and moves by
them each substep; gravity never acts on it, and the speed cap (`WorldDef::max_linear_speed`) applies
to it as to a dynamic body. It may carry a plane shape. The solver never writes its state: every store
in warm start, solve, relax and restitution checks the body type, so a kinematic body steps to the same
bits whatever it pushes. Pairs need one dynamic body, so a kinematic body never touches a static or
another kinematic body. The constraint graph treats it like a static body (no color bit), so all of its
contacts can share a color. Contacts against it use the contact softness, not the static softness. It
has an island, links the islands of the bodies it touches, and sleeps and wakes with them; setting a
nonzero velocity wakes it. `World::set_target_transform(id, pose, dt, wake)` sets the velocities that
reach a pose in `dt`: linear from the center difference, angular `2 (q2 - q1) conj(q1) / dt` on the
shortest arc (a chord approximation, exact as the rotation per step goes to zero). A sleeping body is
woken only when `wake` is set and the motion is above its sleep threshold. Stored type tags: static 0,
dynamic 1, kinematic 2.

### 8.2 Mesh, height-field and compound narrowphase *(as built: ADR-14294)*

- **Static triangle store (`geom::mesh`)**: deterministic scalar f32 BVH (8-bin SAH, longest-axis
  median split, half split), vertex welding via `BTreeMap`, degenerate filtering, counting-sort edge
  adjacency with 8-bit quantized dihedral angles and octahedral vertex rings, `to_bvh_bytes()` golden
  serialization, ray cast (ties broken by lower triangle id), and `visit_overlap_ids` for index-level
  (`TriIndex`) consumers.
- **Unified shape source (`geom::tri_source::TriangleSource`)**: yields overlapping triangles with
  stable `u32` ids, vertices, edge flags, and materials in deterministic source order (BVH traversal
  order for `Mesh`, ascending cell index then triangle 0/1 for `HeightGrid` / `HeightField`), plus
  `triangle_by_id`, `neighbor_normal`, `is_convex_vertex`, and `is_in_vertex_cone`. `HeightField`
  wraps `geom::height::HeightGrid` directly with optional per-cell material/hole bytes (`0xFF` = hole)
  and respects all four `Diagonal` rules so the solver floor and ground query never disagree.
- **Triangle and mesh contacts (`narrow::triangle`, `narrow::mesh_contact`)**: sphere, capsule, and
  convex hull narrowphase against one triangle, plus per-contact triangle caching, Voronoi internal-edge
  ghost filtering (with `1e-5` coplanar flat-edge tolerance and `0.0175` non-flat tolerance), normal
  clustering (`0.996`), `MAX_MANIFOLDS = 8` octant + deepest-separation capping, 4-point cluster
  reduction, `MESH_REST_OFFSET` adjustment, and warm-start carry-over by `(normal, feature_id,
  triangle_index)`.
- **Compounds (`geom::compound`)**: `Compound` holds positioned `CompoundChild` shapes (`Sphere`,
  `Capsule`, `Hull`, or `Mesh`; never nested `Compound`, `HalfSpace`, or `HeightField`) with a
  deterministic static binary BVH, aggregate Steiner mass/inertia, and child-indexed contact keys
  `(body_a, child_a, body_b, child_b)` in `World`.
- **Multi-manifold solver wiring**: `ContactSim` stores 1 inline manifold for convex pairs (zero heap
  allocation) and up to `MAX_MANIFOLDS = 8` manifolds for mesh/height-field pairs; `solver::solve_contacts`
  prepares, solves, relaxes, and stores one `ContactConstraint` per active manifold.

### 8.3 Solver-world snapshot, state hash and command log *(as built: `regia_phys_core::world_snapshot`, ADR-14304)*

- **Tagged binary format (`STATE_TAG = b"phyworld"`, `STATE_VERSION = 5`, ADR-14549, ADR-14729, ADR-15554).** `World::save` writes
  `WORLD_SNAPSHOT_VERSION` (`5u32`), the section count (`8u32`), and eight `[tag: 4][len: u32][payload]`
  sections in fixed order: `WDEF` (world physics settings excluding `Mode`), `STEP` (`step_count`,
  `split_island_id`), `BODY`, `CONT` (contacts with their compound child indices, every active
  manifold including each point’s `support_impulse` and the mesh contact cache, + `contact_ids`), `PAIR` (sorted `(body_a, child_a, body_b,
  child_b)` live pair keys, four `i32` each), `ISLD` (islands + `island_ids`), `SSET` (solver sets + `set_ids`) and `GRPH` (constraint graph colors
  with canonical trimmed body bitsets and ordered contact lists, including overflow). Little-endian,
  `f32` as raw IEEE bit patterns.
- **Exhaustive destructuring and derived state.** Every `save` and `hash_into` destructures every
  struct exhaustively without `..`. Derived state (`broad`, `last_stats`, `fast_bodies`, local
  `WorldDef::mode`, and per-step scratch buffers) is never saved or hashed and is rebuilt or reset on
  restore in a fixed order. `World::restore_snapshot` preserves the target world's `Mode`;
  `World::restore_with_mode` restores a `Mode::Strict` snapshot into a `Mode::Fast` world (or vice
  versa) and continues with identical `StateHash` values.
- **One byte encoding.** `snap::Writer` and `snap::Reader` delegate their primitive encoding and
  decoding to `state::DetWriter` and `state::DetReader`, keeping one little-endian byte codec while
  retaining the `snap` facade (`Marks`/`Layout`, `Ceiling`, `decode_canonical`, `fnv1a`) for stored and
  delta formats.
- **Validation and fuzzing.** `World::load` validates version, section framing, finite bounded scalars,
  unit quaternions, full half-edge hull topology and face/vertex loop closure, pool/slot consistency,
  doubly-linked contact edges, ascending pair keys matching live contacts, SAT/simplex cache bounds,
  canonical trimmed bitsets, and `World::validate()`. Fuzz target `phys_world_snapshot` covers untrusted
  bytes.
  It also checks the relations between lists: a touching contact is listed at its own place in the
  island of its moving bodies and shares that island's solver set, a non-touching contact is in the
  awake set exactly while one of its bodies is awake, live islands and sleeping sets have bodies, joints
  name bodies of the world, and an empty joint slot is free exactly once with no island place. Any
  disagreement is a `bad_value` error.
- **Validating recorder and command-log capture.** `WorldRecorder` supports recording and validating
  modes (reporting the first diverging tick, section tag, and byte offset). `WorldCommandLog`,
  `WorldCapture` and `RecordedWorld` record every mutating `World` call with its tick so a snapshot
  plus command log replays to identical hashes.

- **Hostile-state ceilings and compatibility (ADR-14405).** Step counts are bounded by
  `u64::MAX - 1`, removal counts by `i32::MAX / 2`; runtime increments and removal merges saturate
  at those ceilings. Contact-list traversal must reach every live edge exactly once and check
  previous links from a null head predecessor. A nonempty command log requires `next_seq` greater
  than all stored sequences; an empty log requires zero. Append returns an error on exhaustion
  (`next_seq == u32::MAX`) or decreasing ticks without changing the log or recorded world.
  World snapshots, command logs and captures are transient rollback/diagnostic codecs, not frozen
  project content. Unsupported versions are rejected, without migration or `upgrade-project`
  support. Durable saves require a separately registered content format. Raw-body fuzz targets
  cover World, log and capture decoding; a separate World-frame target covers envelope validation.


### 8.4 Continuous collision integration (ADR-14297, ADR-14361)

CCD per-body state (bullet flag, time-of-impact flag, safety factor, sensor and event flags, filter)
and the last step's continuous hits travel in an optional `CCDS` world-snapshot section after `DISP`;
a world whose CCD state is all default writes no `CCDS` section and keeps its pre-CCD bytes and hash.

Fast convex shapes and convex compound children sweep with child-local transforms. Static mesh and
height-field targets use front-facing triangle TOI, shared BVH/grid queries and the centroid fallback.
Moving meshes and height fields are skipped, including non-static triangle children. A compound's
per-child eligibility uses its transformed centroid motion and rotation radius.

`World::continuous_hit_events` and `continuous_sensor_hits` sort by ascending fraction, then the
respective body/shape id tuple. Shape ids are stored compound child indices, zero for a non-compound.
Sensor collection retains the first eight real strict crossings per moving child in candidate order;
misses and hits equal to the current solid fraction do not reserve slots. Final-solid filtering runs
before event sorting. This differs deliberately from upstream buffer selection.

Discrete pair filters precede child-contact creation. Pre-solve visits all active manifold points in
stored order and rejects the entire child contact on the first veto. CCD supplies its TOI point/normal.
The solver retains one push, position integration and relax per substep. In the equal-mass,
zero-restitution 100 m/s head-on fixture, final x speeds must not exceed `contact_speed + 1e-4 m/s`,
velocities must stop approach, linear momentum must remain equal and opposite, and total kinetic
energy must fall below 1% of its initial value. The overlap-resolution speed cap is 3 m/s by default.

### 8.5 Ragdolls and port deviations *(as built: ADR-14307, ADR-14403)*

The upstream source record is Jolt Physics, MIT, commit
`879106b09be5a88bc68a6316ee5acabd5d28934b` (the file list and notices are in
`docs/ported-sources.toml`). The ragdoll, skeleton/pose/mapper, mass-properties and symmetric
eigensolver ports retain their upstream notices and MIT permission text. The deviations are:

- Plain Rust arrays and `linalg::{Vec3, Mat3, Quaternion, Transform}` replace C++ object streams,
  references, SIMD matrices and engine body interfaces. There is no upstream binary asset codec,
  allocator, reference counting, locking or collision dispatcher. The authored facade format is
  `.ragdoll_v2.ron` (`ragdoll-v2`, [version-1 reference](../formats/ragdoll-v2-ron.md)).
- Strict computation is scalar `f32`, with `DetMath` provider calls and `linalg::sqrt`, fixed loop
  order, deterministic extrema and no fused multiply-add. The Jacobi solver is specialized to 3x3,
  rejects non-finite input, reads the symmetric upper triangle, and caps iteration at 50 sweeps.
  Principal moments are sorted by stable insertion sort; recomposition uses the transpose of the
  orthonormal principal frame rather than a general inverse.
- Stabilization retains dynamic-chain mass redistribution and subtree principal-inertia sums.
  Configurable mass-ratio bounds and the parent increase cap replace fixed internal constants.
  The added minimum principal-inertia ratio defaults to 0.4 for thin limbs; zero disables that
  addition. Singleton dynamic chains retain their mass but still receive the configured inertia
  floor, including a lone dynamic child below a static root. Static and kinematic parts bound dynamic chains. The generic humanoid table, damping, friction,
  masses, limits and motor settings are Regia authoring defaults, not an upstream body table.
- Every parent joint is a Soft Step swing-twist joint. No upstream position solver, hinge-specific
  ragdoll conversion or body-lock API is used. Hard-row frequency/damping and substeps come from
  `JointProfile`. Priorities and root depths are metadata; priority overflow saturates instead of
  wrapping. They do not reorder constraints in this implementation.
- Parent/rest-overlap suppression uses `collide_connected` and impulse-free filter joints rather
  than an upstream group-filter table. Rest overlap uses conservative AABB rejection followed by
  the available convex distance proxies. The temporary negative collision-group field suppresses
  whole-ragdoll self-collision; the complete-world integration maps it to per-shape group filters.
- Skeleton transforms are rigid (no scale). Mapping preserves direct offsets, the longest chain
  between mapped endpoints, unmapped animation locals and locked translations. Initialization and
  translation locks clear existing lists so they can be rebuilt. Mapper slices must cover their
  complete skeletons; the facade fills missing animation channels from the bind pose. Empty world
  poses yield an empty core pose. The opposite-direction quaternion uses the
  core's normalized perpendicular axis. Root translation locks are handled explicitly.
- Per-part motor strength scales frequency by `sqrt(strength)`, stiffness and torque limits by
  `strength`, and stiffness-mode damping by `sqrt(strength)`. Zero selects `MotorState::Off`.
  Positive individual commands wake the ragdoll. Velocity feed-forward uses shortest-arc relative
  quaternion differences and expresses angular velocity in the child constraint frame.
- Kinematic/get-up modes temporarily convert dynamic parts to kinematic motion and save the
  original motion types and mass data. Contacts are invalidated, joints recolored, and motor
  warm starts reset on a transition. Static parts remain static. Full/powered modes restore the
  original types. Temporary kinematic parts bypass gravity, damping and gyroscopic torque.
  Angular velocity targets use the World's documented first-order shortest-arc approximation;
  the usual speed caps still apply. Targets are refreshed using the actual facade step duration.
- Get-up is Regia's cubic smoothstep translation and shortest-arc normalized-quaternion blend
  from the captured world pose. Its completed target is held until a caller changes mode.
  Joint state (per-body collision groups, the joint set, joint island links and each island's and
  solver set's joint list) travels in an optional `JNTS` world-snapshot section after `CCDS`; a
  joint-free world writes no `JNTS` section and keeps its bytes and hash. Transient Ragdoll
  snapshots use layout version 2; older snapshots are rejected.
  Kinematic restoration state participates in the hash only when present, preserving prior
  powered/full and joint-free numeric goldens.
- Complete authoring validation precedes world insertion, including additional-constraint indices,
  body/joint definitions and mass overrides. The facade requires a positive authored substep count
  matching the configured shared World; an asset cannot change other ragdolls' integration accuracy.
  Failed spawns consume neither bodies nor facade ids.
  Negative group ids are injective for input ids `0..i32::MAX`; larger ids are rejected.

Acceptance measurements distinguish the full 50 m/s transient from the 1-degree/1-cm bound after
0.25 seconds of settling. The 30 m/s mesh-corner test uses 240 Hz until the complete-world CCD path
is integrated; its assertions test shape support against the planes with the solver's linear slop.
The 30-ragdoll suite separately checks the existing 60-step numeric golden and a five-second sleeping
pile with actual inter-ragdoll contacts and unchanged resting transforms. No image golden is changed.


### 8.6 Sensors and solver events *(as built: `regia_phys_core::sensor`, `regia_phys_core::event`, ADR-14302)*

- **Event buffers.** `World` owns plain-data buffers for sensor (`sensor_events()`), contact (`contact_events()`)
  and body move (`body_events()`) events. Slices stay valid until the next `World::step`; buffers clear without
  dropping capacity so a steady scene performs no heap allocations for event collection. End-touch buffers are
  double-buffered so pre-step mutations (`destroy_body`, `disable_body`) queue end events for the next step without
  disturbing the last step's readable slice.
- **Canonical ordering.** Every event carries both shape ids, both body ids and both user-data words (from
  `BodyDef::user_data`, optionally overridden per shape by `ShapeDef::user_data`). Order is identical in
  `Mode::Strict`, `Mode::Fast`, after snapshot restore, and when bodies are created in a different order with the
  same ids:
  - sensor begin and end events: `(sensor_shape_id, visitor_shape_id)`;
  - contact begin, end and hit events: `(shape_id_a, shape_id_b)` with `shape_id_a <= shape_id_b` (for hit events,
    `normal` is negated if the contact's internal shape order was reversed so it always points from `shape_id_a`
    toward `shape_id_b`);
  - body move events: `body_id`.
- **Per-shape switches and thresholds.** `ShapeDef` carries `is_sensor`, `enable_sensor_events`,
  `enable_contact_events` and `enable_hit_events`, all `false` by default (matching Box3D; `ShapeDef::sensor`
  sets `is_sensor` and `enable_sensor_events`). Both shapes in a sensor pair must enable sensor events; either
  shape in a contact pair suffices for contact or hit events. Hit events require a confirmed positive normal
  impulse and a pre-solve closing speed strictly above `WorldDef::hit_event_threshold` (default `1.0` m/s,
  mutable via `World::set_hit_event_threshold`).
- **Sensor semantics.** Sensors never create contacts or collision impulses. At the end of every step (including
  `dt == 0`), each enabled sensor runs a prefix-max X-sweep over active convex shapes (`Sphere`, `Capsule`, `Hull`)
  with `enable_sensor_events` set and tests narrowphase overlap via GJK distance `< OVERLAP_SLOP` (or plane
  distance `< OVERLAP_SLOP` for half-space sensors). The sorted visitor list is diffed against the previous step's
  list to emit one begin or end event per pair per transition; `World::sensor_overlaps(sensor)` returns the current
  sorted slice for "inside" queries. Sensors are discrete (not continuous): a body faster than a sensor is thick
  can pass through without events; use a thicker sensor or a shape cast per tick. Convex sensors on different
  bodies detect each other symmetrically; sensors on static or sleeping bodies still detect visitors, and sleeping
  visitors stay listed as inside with no spurious exit or duplicate begin. Sleeping body pairs emit no events.
- **State and snapshots.** Each sensor's current sorted overlap list (`Sensor: DetState + StateHash`) and any
  pending pre-step end events are included in `World`'s `DetState` (`STATE_VERSION = 2`) and `StateHash`.
- **Pipeline-side trigger volumes.** `VolumeTracker` tracks enter, inside and exit transitions for analytic
  `VolumeShape::{Box, Sphere, BelowPlane}` volumes against `VolumeBody` samples in ascending `(volume_id, body_id)`
  order without creating solver bodies, and implements `DetState` and `StateHash`.

## 9. Facade *(contract)*

`regia_physics` keeps its public API (spec 15). The rapier backend stays behind a feature until v2
passes every `regia_physics` test and the bench scenes; a later ADR retires it.

## 10. Acceptance

- Strict goldens identical on x86-64 Linux and Windows, the Deck, aarch64 (qemu, the Pixel) and macOS.
- Each game's goldens and feel tests pass unchanged; none is re-baselined.
- The synthetic repro scenarios (floor disagreement, snaps, energy pump, crease stuck, chunk into a
  wall) pass.


### D2 corrections (ADR-14404)

Canonical geometry hashes include all persistent settings in declaration order; type-specific
corrections intentionally change affected geometry/world words while retaining the primitive hash
seed. Mesh snapshots persist stored triangle order, materials and adjacency, validate indices and
lengths, and rebuild the BVH without renumbering. `World`, `HeightField`, `MeshData`, `Mesh`, `Shape`
and `Compound` snapshots use version 2 (`bad_version` for version 1); no frozen content format changes.
Polygon holes suppress closed cells touched by their interior or boundary under the selected hole
mode. Collision patches are evaluated at lattice vertices before triangulation and bounds. Custom
interpolation (including `within_cell`), rules and wave callbacks are outside the portable snapshot
and hash contract; restore rejects their custom tags. Hull input caps count authored entries before
deduplication. Deformation `unit_m` scales positions, radii and magnitudes; i128 arithmetic and distant
coordinate rejection support positive i32 inputs without overflow before saturation.

### Debris tick replay corrections (ADR-14357)

Burst trajectories live in `debris::replay`: `tick_replay_at` and `tick_replay_at_mode` return typed
errors for invalid/non-finite inputs, arithmetic overflow, unsupported geometry, and caller-selected
work exhaustion. The default rule sweeps each Euler segment, resolves incoming surface-relative
hits at their impact normals, recovers below-support starts, and permits multiple impacts per tick.
`LegacyEndpoints` explicitly retains historical endpoint collision for replay bits. This is discrete
tick replay, not a closed-form continuous arc. The analytical and rigid tiers remain distinct.

`debris::floor::DebrisFloor` is shared by every tier. `FloorQueryAdapter` routes layered support to
`floor_under` and rest to `rest_floor` with full hull clearance; `RawGrid` is explicit. Its complete
sweep hook covers the same geometry, holes, and displacement. Built-in two-triangle grids visit
intersected cell candidates; unsupported interpolation requires a custom complete query.
`physics.debris_replay` exposes a read-only Strict plane probe with finite state and hash output;
see `book/agents/debris-replay.md`. Fast equality requires the default IEEE environment on entry.

### 10.1 Sensor/event lifecycle clarifications (ADR-14433)

Changing `World::set_hit_events_enabled` invalidates cached contact relative poses, so its new value
applies at the next step even if neither body moved. Teleporting through `World::set_transform` wakes
touching partners, including a sleeping dynamic body resting on a static support, so separation emits
contact-end events. `BodyId` is a reusable slot index on this single-shape base. Event consumers check
`World::is_shape_alive(event_shape_id)` before accessing the corresponding body; checking body-slot
occupancy alone cannot distinguish a destroyed body from its replacement. Shape handles are world-local.
The core's host-owned inspection and headless verification surface is documented in
`book/agents/phys-core-events.md`; live facade methods remain the facade's integration work.

The pinned upstream sensor task appends swept hits before diffing its overlap lists. The current
stage deliberately exposes discrete end-of-step occupancy, not that combined upstream behavior;
continuous crossings are a separate integration surface. This is a recorded port deviation, not a
statement that the upstream revision lacks continuous sensor detection.

## 11. Vehicle contact and snapshot details *(ADR-14378)*

Wheel controller grip is the configured tire coefficient multiplied by
`max(surface_friction, 0) / max(surface_friction_reference, 1e-6)`, dividing first and then
multiplying, with each operation rounded to `f32`. The reference coefficient is a public wheel
parameter, default `0.6`. Contact updates refresh all live tire settings without discarding valid
warm-start impulses. Awake chassis and dynamic supports wake each other before solver state
preparation so suspension and tire impulses have equal/opposite linear reactions. Stable fixed-point
passes propagate wakeups and minimum rest timers across a batch, including shared dynamic supports.

Partially rounded cylinder casts preserve axle width with two radial support rings at
`+/- max(half_width - rounding, 0)` along the axle. Their plane prediction and TireJoint lean
clearance use the same radial-disc, axle-segment and rounding-sphere support. The public tire
rounding fraction defaults to `1.0`, retaining the original fully rounded constraint arithmetic.
The wheel proxy remains a twelve-sided radial approximation; the fully rounded cast retains
its smooth normal reconstruction.

Every saved vehicle field contributes to its deterministic state hash, including wagon tuning,
frame caches and the saved tire force-telemetry scale. Derived solver caches are rebuilt in
prepare. Snapshot both World and the externally owned vehicles; reattach custom function hooks
after restore. TireJoint, Wagon, WheelDef, WheelState, WheeledVehicle and TrackedVehicle use
snapshot version 2 for the extended tire profile and material reference layouts. These are
runtime snapshots, not frozen asset formats; incompatible versions are refused.

### Solver scheduling *(as built: ADR-14396)*

`solver::schedule` adds opt-in four-class priority color bands and maximum per-island substep
requests of 1, 2 or 4. Contact pairs and joints can carry priorities; dynamic bodies and active
joints can request substeps. Static ground does not merge islands, while contact between dynamic
bodies does; a connected stack uses the requesting ragdoll's multiplier. Kinematic links and
conservative islands pending a split follow the existing island lifecycle. No defaults change.
One active priority class retains the original graph layout. Several classes share the 23 regular
colors and use per-class serial overflow before the band's regular colors. Bands run ascending,
including across contact and joint stages. The optional schedule is in World snapshots (the optional `SCHD` section)
and hashes, with empty defaults contributing no new hash words. The agent controls, overflow
inspection, and tests are documented in `book/agents/physics-solver-scheduling.md`.

Priority-isolation refinement (ADR-14464): the 23-color budget is partitioned within each island,
not from the whole world's awake class count. Disconnected islands may reuse a color number for
different priorities; global solve stages still run classes ascending. Single-class islands retain
their full palette and original joint-then-contact order. A distant island's sleep transition or
substep multiplier therefore does not resize their palette. Priority masks and retained contact
order are derived scratch, rebuilt from saved graph/island state and excluded from snapshots and
hashes.

A priority setter that reduces an active multi-class island to one class immediately rebuilds
that island's full palette. The graph itself carries the edit into snapshots taken before the
next step; no previous-class cache is saved or required. Unedited islands retain their layout.

Sectioned snapshots and substep hooks (ADR-14733): the schedule is the optional `SCHD` section of
the sectioned World snapshot, written after `JNTS` only when a request differs from the default,
so unscheduled worlds keep their bytes and hashes. A step run with a `SubstepConstraintHook`
(vehicles) solves every island at the base substep rate: the hook's constraints act on states the
solver cannot attribute to an island batch. Priority bands still apply, and the hook solves after
the first band's joints, which is the unbanded joints, hook, contacts order.

### Mesh-contact admission qualifications (ADR-14372, ADR-14729)

Mesh topology is fixed by validated construction. Unrepresentable counts and non-finite derived
arithmetic are rejected. A mesh snapshot stores the canonical fields (vertices, triangles,
materials, adjacency tables and vertex rings) and no tree or content hash. Restore checks counts,
triangle indices, finite geometry and that the stored adjacency matches the adjacency recomputed
from the triangles, then rebuilds the BVH, tree height, bounds and material count. Mesh scale is
validated separately (`Mesh::with_scale` returns `None` when the scaled geometry is not finite).
Height fields collide with clamp or outside-rejection edges only; wrap and custom edges are refused.
Bilinear and custom interpolation collide as the rising-diagonal two-triangle surface, and attached
patches do not change the collision surface. Collision ends at the finite grid boundary.
`HeightGrid` itself is a query store; wrap it in `HeightField` for contacts. Scaled-mesh overlap
keeps the unscaled query box widened by one ulp per side and a closed triangle-box test. Candidate
cache validity includes the source pose. Smooth-flat ghost filtering also requires co-oriented
normals. Triangle material ids are exposed by queries; solver mixing remains body-only. Changed
transient framed-state codecs advance to version 2 and the world snapshot to version 4; older
frames are rejected with `bad_version`, without a content migrator. Core-library corrections add no
agent protocol method.

## 12. Controller seam *(as built: `regia_phys_core::seam`, ADR-14779)*

`Seam` owns the solver `World`, the controller pool (bodies of the hookable contact pipeline,
`collide::step_contacts`) and the controller → stand-in links. It exposes one `step`, one event
slice (`SeamEvent`, ordered by kind, lower entity id, higher entity id), one `DetState` and one
`StateHash`.

- **Pair kinds.** Each tick `SeamHooks::pair_kind` decides every (controller, body) pair from saved
  state. Default `mass_ratio_kind`: static, kinematic, or `mass ≥ obstacle_mass_ratio × controller
  mass` (default `1.0`) is an *Obstacle*; any other dynamic body is *Push*. `Seam::refilter`
  re-runs the rule and rebuilds the solver's pre-solve veto table in one call.
- **Obstacle pairs** are resolved by the controller pipeline as a wall (normal `(1+e)·closing`,
  side friction limited by `obstacle_friction`), and `SeamHooks::obstacle_reaction` gives the body
  the exact opposite impulse at the contact point before the solver step. The solver never makes a
  contact between that body and the stand-in.
- **Push pairs** are resolved by the solver: the controller's stand-in (kinematic, moved old pose →
  new pose by target transform, restitution `stand_in_restitution`, default 0; or `Driven`, a
  dynamic body of the controller's mass on a force-limited motor joint) pushes the body. The
  impulse summed over substeps becomes one `Push` event, and `SeamHooks::push_reaction` (default
  the exact opposite impulse at the center of mass) is applied to the controller at the start of
  the next tick.
- **Tick order:** re-filter; pending reactions; controller pipeline; stand-in targets; solver step;
  push events and reactions; sorted event list.
- **Energy:** with `μ = m/M` (light over heavy side) and restitution `e`, a pair gains no kinetic
  energy iff `μ ≤ (1-e)/(1+e)`; several bodies pushed from rest in one tick (`σ = Σm/M`, `e = 0`)
  keep `1 - σ + σ²` of it. A kinematic stand-in pushing more than its controller's mass in one tick
  can add energy; `Driven` bounds it by the controller's mass and the motor force.
- **Shapes (ADR-15574):** `collider_to_shape` keeps the sphere/box/bounding-sphere mapping when
  no model is attached. `collider_to_shape_with_model(shape, Some(model))` maps `ColliderShape::Hull`
  through `Shape::from_collision_model(model)` to `Shape::Hull` (single convex part) or
  `Shape::Compound` of `Shape::Hull` children (multi-part hull). `Seam::add_controller_with_hull`,
  `Seam::create_body_with_hull`, and `Seam::set_controller_hull` attach an `Arc<CollisionModel>`
  that feeds both the solver shape and `PipelineHooks::hull` inside `collide::step_contacts`, so
  concave multi-part notches let both Push and Obstacle bodies pass cleanly while solid parts
  collide. `Seam::remove_controller` and `Seam::remove_body` remove entities cleanly, and
  `Seam::controller_geometry`, `Seam::body_geometry`, and `Seam::geometries` expose read-only
  `SeamGeometry` views (`EntityId`, pose, `ColliderShape`, `Option<&CollisionModel>`, `&Shape`) for
  segment queries.
- **Custom controller drivers (ADR-15574):** `Seam::step_with_driver` accepts a `ControllerDriver`
  whose `drive_controller` runs between pending push reactions (step 2) and controller contacts
  (step 3) and whose `after_controller_contacts` observes the post-contact pose and velocity.
  `regia_phys_core::hover::AxisHoverSeamDriver` drives `HoverRules::AxisSpringLaw` controllers, and
  `regia_detsim::hover::host::HoverSeam` drives deterministic `HoverBody` fleets over `FloorSampler`
  or `FloorQuery` (`LayeredGround`) while remaining bit-identical to `HoverFleet::step_all` on
  untouched hulls.
- **Snapshot and hash (ADR-15574):** `Seam::STATE_VERSION` is `2`, storing a content-deduplicated
  `CollisionModel` table (`CollisionModel::encode`/`decode`). `Seam::hash_into` leaves the hash
  unchanged when no model is attached and folds attached models under tag `SEAMHULL` otherwise.
- **Not covered:** a controller standing on a moving solver body is not carried.
- **Closing speed:** a Push event's `closing_speed` is the body's pre-solve point velocity relative
  to the stand-in along the normal, taken when the pair's current run of touching ticks began.

## 11. Optional bake tools *(as built: ADR-15416)*

`regia_phys_core`'s default-off `tools` feature exports `tools::cave_carve`. It is enabled only by bake hosts, never by a runtime dependency. `carve(Mode, grid, tops, roofs, sides, params, quantizer)` returns an independent raised map, former terrain floors, solid walls/ceilings, full-plan mouth lintels, rectangular mouth holes, selected samples and counts. `split_shell` separates an outward-wound mesh using a caller threshold.

Clearance, role thresholds, geometric tolerances and the lowered sample budget are `CarveParams`; no game tuning is an engine default. `HeightQuantizer::raw_sample` is the pure storage hook; geometry uses the decoded `raw * height_scale` product. The grid must use two-triangle interpolation, have positive scale and no overlay patches. Invalid inputs return `CarveError` and stable lowercase codes without mutating caller data.

Cell triangles come from the grid's `TriangleSource`, preserving its interpolation diagonal and holes. Sample and cell ordering is ascending stored `(column, row)`; per-cell triangle order belongs to the source. Solid output is lintels, steep floors, then reversed raised faces. `Carve::merge_into` uses `StaticTriSet::merged_with_holes`, preserving the base fingerprint and the store's deterministic triangle-id rules. Persist the map and merged static set through their existing snapshot/hash contracts; transient bake scratch and diagnostics are not simulation state. See [the cave bake agent guide](../../book/agents/cave-carve.md).
- **Agent surface (ADR-15574):** `detsim.hover_hull_seam` (`book/agents/hover-hull-seam.md`).
- **Projectile hull cast (ADR-15628):** `HullScanHits` and `detsim.projectile_hull_cast` test a swept sphere against seam and physics-core hull planes (a reject-only segment grid, not the bounding sphere). `HitHistory::cast_hulls` answers the same slab at a rewound pose without a new saved volume. `book/agents/projectile-hulls.md`.

## 13. Layered hover floors, ceilings and surface tags (ADR-15612)

Hover on triangle meshes, tunnels, moving structures and ceilings uses `FloorQuery` and
`LayeredGround`. This does not change the solver-contact rule in § 12: a controller standing
on a moving solver body is still not carried by contact. Floor-query rise is the hover path
that copies a body floor's centre-of-mass linear Y into the hover step.

- **Surface tags.** `SurfaceTag` is `Ground(u16)`, `Hazard(u16)` or `Opening`. The `u16` is a
  host id. The engine stores it and applies no damage, friction or name. `Ground(0)` is the
  untagged floor. `Opening` is not a support. Tags are an optional side slice on
  `LayeredGround` (`with_surface_tags`), indexed by dense triangle id. They are not stored in
  `StaticTri` and do not change `stattris` v2. A missing entry reads as `Ground(0)`.
- **Selection.** With no tag slice, floor selection is unchanged. With a slice, triangles
  that do not support drop out of the floor, nearest and rest candidates. If every in-reach
  floor still supports, the chosen triangle matches the untagged selector. `hover_surface`
  reports an `Opening` that is the highest in-reach floor triangle
  (`height <= y + step_up`, then the smallest id) even when the support under the craft is
  terrain or the sample is free fall.
- **Fingerprint.** The layered fingerprint starts with the historical terrain and surface mix.
  A tag slice, including an empty one, then mixes class byte `2`, the slice length as a
  little-endian `u64`, and each tag's three fingerprint bytes. A ceiling gap is not mixed.
  Omitting the slice leaves the fingerprint unchanged.
- **Body floors.** `BodyQueryBackend::floor_motion` returns centre-of-mass linear velocity
  and a host tag. The default is zero velocity and `Ground(0)`. Hover rise is `linear[1]`
  only. `BruteForceBodyBackend` reads the live body's linear velocity. Rotating rim speed is
  not derived. `user_data` is not read.
- **Ceiling.** `with_ceiling_gap(gap)` opts in. The integrator samples `HoverSample::ceiling`
  once at tick start. After the horizontal bounds clamp and again after the floor snap, if
  `pos.y > limit` then `pos.y = limit` and a positive `v.y` becomes `0`. `None`, a non-finite
  limit, or `pos.y <= limit` leaves the step unchanged. The limit is `ceiling_height - gap`
  when both are finite. `gap` of `0` lets the origin meet the ceiling.
- **Outcome.** `HoverOutcome::surface` is the tag from `hover_surface` at the start of the
  tick, before the position update. `HoverSample::tag` defaults to `Ground(0)` and
  `HoverSample::ceiling` defaults to `None`.
- **Agent surface.** `detsim.hover_layered` (`book/agents/hover-layered.md`). Codes:
  `hover_bad_params`, `hover_bad_input`, `hover_steps_limit`.
- **Tow and carry (ADR-15625):** `HoverTowCarry` is a sibling of `HoverSeam`. A rigid grapple holds a target hull at a fixed offset with a mass gate (equal mass attaches; a heavier target does not). Carried cargo follows the carrier pose and keeps that pose on detach or carrier death. The towed hull stays a seam controller and still collides with the world. The book does not mix into `HoverSeam::hash_into` and does not bump the seam snapshot version. Agent surface: `detsim.hover_tow_attach`, `detsim.hover_tow_detach`, `detsim.hover_tow_state` (`book/agents/hover-tow-carry.md`).
