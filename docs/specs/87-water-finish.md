# 87 — Water finish: shore bake, shoaling, floating bodies, surface queries on every water kind

Status: proposed with ADR-1828. Extends `docs/specs/water.md` (ADR-1399, ADR-1620); the items it
closes are in that spec's § 5 ("Not yet"). Crates: `regia_terrain::water_body` (`shore`, `float`,
`query`) and `regia_framework::buoyancy`. Agent page: `book/agents/water.md` (sections "Shore" and
"Floating bodies"). Sources: public papers only (§ 11); no other engine's documents or code.

## 1. Purpose

The runtime water draws streams, lakes, the sea and each terrain's shoreline plane, with a
trochoidal swell and an exact CPU surface (ADR-1620). Three things stop gameplay from trusting it:

1. **The shore.** A plane knows nothing about the bed under it. A swell runs at full height up to
   the waterline and through the land; there is no shoreline foam on planes; a terrain's plane
   spans the whole map, so a surface query on a hilltop answers "water".
2. **Floating.** Nothing floats. Boats, crates and debris need a buoyant force from the same
   surface the frame draws.
3. **One question for every kind.** `water.surface` takes the first body in entity order, not the
   water that is actually on top, and it does not know whether the bed is above the level.

This spec adds a **shore bake** (a distance and depth field per plane body over a bed), **shoaling
and breaking** of the swell from that field, **shore foam**, **floating bodies** driven by the
water surface, and a **world surface query** that answers for every body kind (level plane, swell
plane, ribbon, terrain plane) with the bed taken into account.

## 2. Shore bake (`regia_terrain::water_body::shore`)

```rust
pub const SHORE_FORMAT_VERSION: u32 = 1;
pub const MAX_SHORE_SIZE: u32 = 1024;          // texels per side, at most
pub const MIN_SHORE_CELL: f32 = 0.25;          // m

pub struct ShoreField {                          // serde; a cache, not content (§ 2.3)
    pub format_version: u32,
    pub origin: [f32; 2],                        // world x, z of texel (0, 0)'s center
    pub cell: f32,                               // m per texel
    pub size: [u32; 2],                          // texels along x, z
    pub level: f32,                              // the water level it was baked for
    pub distance: Vec<f32>,                      // signed horizontal distance to the shoreline (m): + in water, − on land
    pub depth: Vec<f32>,                         // level − bed (m): + in water, − on land
}
pub struct ShoreSample { pub distance: f32, pub depth: f32 }
pub struct ShoreBakeDesc { pub level: f32, pub min: [f32; 2], pub max: [f32; 2], pub cell: f32 }

impl ShoreField {
    pub fn bake(desc: &ShoreBakeDesc, bed: impl Fn(f32, f32) -> f32) -> Result<Self, ShoreError>;
    pub fn bake_terrain(map: &TerrainMap, level: f32, min: [f32; 2], max: [f32; 2]) -> Result<Self, ShoreError>;
    pub fn sample(&self, x: f32, z: f32) -> Option<ShoreSample>;   // bilinear; None outside
    pub fn to_bytes(&self) -> Vec<u8>;  pub fn from_bytes(bytes: &[u8]) -> Result<Self, ShoreError>;
    pub fn stats(&self) -> ShoreStats;  // wet fraction, max depth, shoreline texels
}

#[derive(Component)] pub struct WaterShore { pub field: Arc<ShoreField> }   // on the body's entity
```

### 2.1 Algorithm

1. Sample the bed at every texel center (`origin + (i, j) · cell`); `depth = level − bed`.
2. Wet texels are `depth > 0`. Compute the exact squared Euclidean distance transform of the wet
   set and of the dry set by the separable lower-envelope-of-parabolas method (Felzenszwalb and
   Huttenlocher 2012): one 1D pass per row, then one per column, O(n) each.
3. Signed distance: a wet texel stores `+(√d_dry − cell/2)`, a dry texel `−(√d_wet − cell/2)`, so
   the zero crossing sits between the two texels that straddle the shoreline. A field with no
   shoreline stores `±(max(size[0], size[1]) · cell)` everywhere (all water or all land).
4. The texel count is `⌈(max − min) / cell⌉ + 1` per axis, at least 2; `cell` is raised (never
   lowered) until both sides fit [`MAX_SHORE_SIZE`]: first to `longest / (MAX_SHORE_SIZE − 1)`, then
   by single `f32` ulps while rounding still leaves a count over the cap, so the far edge always lies
   inside the field (ADR-5817); it is at least [`MIN_SHORE_CELL`]. `bake_terrain` uses
   `max(map spacing, MIN_SHORE_CELL)`.

The bake is a pure function of its inputs (no threads, no hashing order): the same bed and
description give the same bytes on every platform (IEEE `f32` arithmetic in a fixed order, `sqrt`
is correctly rounded).

### 2.2 Runtime

- `WaterPlugin` bakes a `WaterShore` for every terrain water body (`TerrainWater`) when the
  plane changes or the field is missing, and at most every `SHORE_REBAKE_FRAMES` (32) frames
  after the terrain was deformed (`water_shore_bake` span); with the switch off it bakes nothing. A host bakes one for
  its own plane body with `ShoreField::bake_terrain` (or `bake` with any bed function) and inserts
  `WaterShore` on the body's entity. Ribbons never use a field (their banks are their width).
- `WaterSettings::shore: bool` (default `true`, agent `water.set { shore }`) is the runtime
  switch: off, no field is used by queries, shoaling or the frame, and the terrain bakes are kept.

### 2.3 Format and migration

`ShoreField` serializes with postcard behind an 8-byte header (`b"RGSH"`, `format_version` as
`u32` little endian). It is a **derived cache**, not authored content: it is rebuilt from the
terrain and the level, never hand-edited, and it is not registered in `docs/specs/12-assets.md`
§ 4a. Migration: a reader that finds another `format_version` returns
`ShoreError::Version { found, expected }` and the caller re-bakes; no migrator is needed and
`regia upgrade-project` has nothing to do. If a later version makes the field authored content, it
gets registered and frozen then.

## 3. Shoaling, breaking and shore foam

With a field and `shore` enabled, each swell wave of a plane or outline lake is scaled by
the local depth `h` at its rest point, interpolated bilinearly from the field.

- **Shoaling** (linear theory, energy-flux conservation): `Ks = 1 / √(tanh(kh) · (1 + 2kh / sinh(2kh)))`
  with the wave's deep-water `k`, `kh` clamped to at least `1e-4`; at `kh ≥ 2π` (a wavelength of
  depth, where the factor is within 5e-5 of 1) it is taken as 1: deep water.
- **Breaking** (McCowan 1894 breaking index `γ = 0.78`): the shoaled amplitude is capped at
  `γ h / 2`; at `h ≤ 0` the wave is gone. Scale `s = clamp(min(Ks, γ h / (2 A)), 0, SHOAL_MAX)`
  with `SHOAL_MAX = 2`.
- The horizontal and vertical amplitudes take the same scale (the steepness is kept). The scale is
  treated as locally constant in the derivatives (the slowly varying bed of ray/WKB theory), so
  normals, velocity and the Jacobian keep their ADR-1620 form with scaled amplitudes; the Newton
  inverse is unchanged.
- **Breaker foam:** `breaking = smoothstep(0.7, 1.0, max over waves of (Ks A) / (γ h / 2))`.
- **Shore foam:** `shore = smoothstep(wet_width, 0, distance)` for `0 ≤ distance` (the look's
  `wet_width` is the band). A surface query reports both; the frame adds them to the whitewater
  term on High and Ultra. Low binds no field (§ 9).
- **Dry land:** a query at a point whose field depth is `≤ 0` misses the body (the bed is above the
  water there).

CPU (`swell.rs`, `shore.rs`) and GPU (`water_body.wgsl`) evaluate the same terms in the same order;
the constants are pinned by text, as for the swell.

### 3.1 Turned swell and the wet boundary (ADR-17351)

The preceding cap describes shoaling alone. `shore_refraction` opts the draw and live queries
into the same additional terms. Use the weight `w` from ADR-16308 at the nonnegative
part of the shore distance. With no travel direction, follow the bed uphill along `−∇h`.
If neither gives a direction, keep the incident wave. Blend each sine and cosine as
`(1 − w) incident + w turned`, where the turned phase is `φ − ω(t + T)`. Reduce
`φ − ωt` in double precision before subtracting `ωT` in single precision. Snapping
the grid origin only affects the incident phase. Differentiate `T` from the same bilinear
footprint for both tangents. Blend the horizontal direction toward the baked unit vector, decoding directions
before interpolation. With speed ratio `q = min(1, k₀/k(h))`, Snell gives
`sin α = q sin α₀`. Let `a = w smoothstep(0, 0.25, cos α₀)` measure the incoming share.
The focusing factor is `1 + a (√(cos α₀ / cos α) − 1)` with the two cosines in the
quotient floored at 0.05. Multiply the shoaled vertical amplitude by this factor and
the horizontal amplitude by this factor times `1 + w (q − 1)`. The travel time already
includes the phase delay.

On an incoming wave use the larger of the breaker amplitude and the tapered run-up height.
Start with `min(A, |∇h| √(2A λ))`, taper toward zero over one such height on land and two
in water, multiply by `a`, and suppress slopes outside 0.005 to 1.0. The uplift is vertical.
Compare the resulting height with the bed at the displaced position for wetness and depth. The separate
swash strip still controls its foam handover.

Plane waves use the inverse. Outline waves use the same rest sample with displacement
restricted to y, including FFT, and retain all holes. Subdivide whole triangle levels at
shared edge midpoints to avoid cracks. Mesh water clips against its actual triangle elevation
relative to the field level. Its unperturbed shading normal is the upward geometric normal.

## 4. World surface query (`regia_terrain::water_body::query`)

```rust
pub fn surface_at<'a>(bodies: impl IntoIterator<Item = BodyRef<'a>>, x: f32, z: f32, clock: &WaterClock,
    shore: impl Into<ShoreMode>, wake: Option<&WakeField>)
    -> Option<(Entity, WaterSurface)>;
pub fn raycast_all<'a>(bodies: impl IntoIterator<Item = BodyRef<'a>>, origin, direction, max_distance, clock, shore, wake)
    -> Option<(Entity, WaterHit)>;
#[derive(SystemParam)] pub struct WaterQuery<'w, 's> { … }   // .surface(x, z, wake), .raycast(o, d, max, wake)
```

- Level planes return their level, ribbons their sloped surface, and mesh bodies their top
  triangle. Swell and FFT waves displace planes and outlines. A terrain plane uses its bake.
  Boolean shore arguments select shoaling or no field. Passing `ShoreMode::Refract` also
  enables § 3.1. The live query uses the settings and applies wakes after selecting the wet
  surface. A wake by itself cannot wet a dry bank.
- Overlapping bodies: the **highest** wet surface wins (ties: the lower entity, in `Entity` order, which is the
  order of `to_bits()`, the id agents see; not the order of the index, ADR-5817). A hilltop under a
  terrain plane is dry (field depth ≤ 0) and answers nothing; a lake above the sea answers the lake.
- `raycast_all` returns the nearest hit over all bodies.
- `WaterSurface` gains `depth: Option<f32>` (field depth, a ribbon's authored depth), `shore_distance:
  Option<f32>`, `breaking: f32` and `shore_foam: f32`.

## 5. Floating bodies

### 5.1 Math (`regia_terrain::water_body::float`)

```rust
pub struct FloatPoint { pub offset: [f32; 3], pub radius: f32 }            // a sphere in the body's frame
#[derive(Component)] pub struct Floater {
    pub points: Vec<FloatPoint>,   // ≤ MAX_FLOAT_POINTS = 64
    pub fluid_density: f32,        // kg/m³ (1000 fresh, 1025 sea)
    pub linear_drag: f32,          // N·s/m at full submersion, relative to the water's velocity
    pub angular_drag: f32,         // N·m·s at full submersion
}
impl Floater { pub fn sphere(r) ; pub fn box_points(half_extents, counts: [u32; 3]) ; pub fn validate() }
pub fn float_forces(f: &Floater, pose: &FloatPose, water: impl Fn(f32, f32) -> Option<WaterSurface>, gravity: f32)
    -> FloatForces;   // force, torque about the center of mass, submerged volume and fraction, wet points
#[derive(Component)] pub struct FloaterState { … }   // the last step's FloatForces, for the agent
```

- For a sphere of radius `r` centered at `p`, sample the center and four axial offsets
  of length `r/√2`. With two or more valid spheres in the first 64, rotate the x and z
  offsets with the hull. For a lone ball keep the offsets horizontal so spin cannot
  change its draft. At `q = p + offset` use `s = clamp(y_s − (q.y − r), 0, 2r)` for each
  tap. Each contributes one fifth of the spherical cap `π s² (3r − s) / 3` to `V`.
  Dry taps and inverse misses above half the radius or non-finite contribute zero.
  Apply each tap's buoyancy vertically at its horizontal offset for torque. Count a
  sphere once when any tap is wet. Keep drag at its center with the center velocity or
  the first wet flank's velocity. Apply at most 64 spheres, even for an unvalidated grid.
- Drag per point: `−linear_drag · (V / V_total) · (v_point − v_water)`, `v_point = v + ω × (p − c)`,
  `v_water` from the surface query (orbital velocity plus drift or flow, so a stream carries a
  floater downstream); angular drag `−angular_drag · (V_sub / V_total) · ω`.
- `box_points` fills a box with `counts[0] · counts[1] · counts[2]` spheres (`n³` for a cube grid)
  whose total volume equals the box's (radius `(3 · cell volume / 4π)^(1/3)`, which is
  `(3 / 4π)^(1/3) · edge / n` for equal counts), so Archimedes' draft holds on average.
- Pure: same inputs, same bits. No allocation per call.

### 5.2 Physics (`regia_framework::buoyancy`)

`regia_framework::buoyancy::BuoyancyPlugin` (layer 3: layer-2 systems do not depend on each
other, `docs/02-architecture.md` § 1) adds `apply_buoyancy` to `FixedUpdate`, after `advance_water_clock` and before
`PhysicsStep`: for every dynamic body with a `Floater`, it reads the body's pose, velocities and
center of mass from `PhysicsWorld`, evaluates `float_forces` against the world surface query (§ 4,
with the shore switch), writes the result as the body's `ExternalForce` and a `FloaterState`, and
removes the `ExternalForce` it wrote the step the body leaves the water (no sphere touches it). A
host that sets its own `ExternalForce` on a floater in the water has it replaced; it adds a separate
force body or joint instead (spec note). A body that stays dry gets no `ExternalForce` from the
bridge and keeps one the host gave it. The system is client-only (`regia_framework` feature
`client`, ADR-2014). Span `water_buoyancy`.

### 5.3 Exact hull buoyancy (`regia_terrain::water_body::hull_float`, ADR-16720)

An option beside the spheres of § 5.1; a body without the component behaves as before.

```rust
#[derive(Component)] pub struct HullFloater {
    pub vertices: Vec<[f32; 3]>,   // body frame, 4..=MAX_HULL_VERTICES = 256
    pub triangles: Vec<[u32; 3]>,  // outward counter-clockwise, 4..=MAX_HULL_TRIANGLES = 508, closed and convex
    pub fluid_density: f32, pub linear_drag: f32, pub angular_drag: f32,   // as Floater
}
impl HullFloater { pub fn new(vertices, triangles) ; pub fn cuboid(half_extents) ; pub fn volume() ; pub fn validate() }
pub fn hull_forces(h: &HullFloater, pose: &FloatPose, water: impl Fn(f32, f32) -> Option<WaterSurface>, gravity: f32)
    -> FloatForces;
// regia_framework::buoyancy
pub fn hull_floater(shape: &ColliderShape) -> Option<HullFloater>;   // a box or a convex hull's points
```

- One surface query per step, over the centroid of the hull's volume. The height and normal there
  are the plane that cuts the hull. Tetrahedra from the hull's lowest vertex to every triangle are
  clipped by the plane in closed form (one, two, three or four wet vertices); their sum is the
  submerged volume `V` and its centroid, the center of buoyancy `b`.
- Buoyancy `ρ g V` acts straight up at `b`; torque `(b − c) × F` about the center of mass `c`. A
  hull wholly under water is pushed at the centroid of its volume.
- Drag at `b`: `−linear_drag · (V / V_total) · (v_b − v_water)`; angular drag as in § 5.1.
  `wet_points` counts the vertices under water.
- No force: no water over the centroid, a hull without a usable shape (counts, indices, numbers
  that are not finite, nothing enclosed), a `miss` that is NaN or over half the radius of the
  sphere with the hull's volume. `validate` also checks that the triangles close (each edge once
  in each direction) and are convex to 0.1 % of the hull's size; it is for load and edit time.
- On a body with both components the bridge uses the hull; removing it goes back to the spheres.
  Everything else in § 5.2 (order, force ownership, `FloaterState`) is the same. The hull
  leaves one wake (§ 5.5), at the body and with its own velocity and submerged share.
- Limit: one plane per body, so a wave shorter than the hull is seen only at its center, and a
  hull whose center is over land gets no force. Use spheres for long hulls in short waves.
- Pure, no allocation per call, only `+ − × ÷` on `f32`: same inputs, same bits.

### 5.4 One water force per body (ADR-17186)

The framework chooses the first configured component in this order.

1. `water_body::ExactHullFloater` (also `hull_float::HullFloater`) uses § 5.3.
2. `Floater` uses the spheres in § 5.1.
3. `water_body::HullFloater` (`hull_water::HullFloater`, ADR-16500) keeps its
   per-face drag, damping and submerged volume over one or more closed solids.
4. An enabled shell on a dynamic body or aircraft uses the shared patch calculation
   for buoyancy, lift, drag and water entry (ADR-17126).

This preserves both established floater precedence rules. The selected component
owns water forces even on dry steps. A competing shell still evaluates air loads.
Recorded patch samples are suppressed for the step and remain available after a
floater is removed. When a floater stops owning the body, release its previous
water force before the next physics step, preserving any host replacement.

All use the world query in § 4. The exact hull clips against the sampled plane at
its centroid and uses the floater's density and the sampled current. Shell patches
sample independently. A host can publish a window of the CPU swash strip with
`swash_water_patch` before the fixed step. It reconstructs cell-centered current
from adjacent faces and omits triangles with a dry corner. Record that water mesh
as input for replay. GPU wetness and spray remain visual.

Conversion is explicit. `HullSource::convert` copies every closed part to a named
shell and returns the density override. Remove the floaters to hand off water
loads. `HullSource::compare` runs both versions in separate still-water worlds
with the same mass, center of mass and body-aligned moments. Release from rest,
level, with 42% of the bounding height below water. Run 900 steps at 60 Hz.
Settling requires at least the last second below 0.02 m/s in heave and 0.02 rad/s
in rotation. Compare signed water height above the origin, nose-up pitch and
settling time within 1% of the height, 1 degree and 3 seconds respectively.
An unsettled trial fails the bounds and has a null settling time.

### 5.5 Wakes (ADR-15176, ADR-17351)

Track horizontal travel separately for each wet sphere in world coordinates. A sphere
emits after 0.25 m of travel from its last patch. Scale by its relative speed including spin
and its share of total displaced volume. Hull and sphere forces read the history at the
start of the fixed step. Write the new rings afterward in entity and sphere-index order,
so archetype changes cannot change which floater feels a wake early or which patch is
evicted. Both samplers consume all live entries of the
256-patch ring in storage order. Binding 10 carries two vectors per ring after the shore
header. The GPU samples height at displaced vertices and slope and foam at fragments.
Lava ignores this field. Disabling wakes preserves the history while suppressing both
emission and sampling. Contact ripple sprites remain independent.

## 6. Agent protocol (`book/agents/water.md`)

| Method | Change |
|---|---|
| `water.state` | each plane body reports `shore`: `null` or `{ size, cell_m, level, wet_fraction, max_depth_m, shoreline_texels }`; the switch is the top-level `shore` field, beside the other settings (ADR-5817) |
| `water.set { shore: bool }` | the runtime switch (§ 2.2) |
| `water.set { shore_refraction, wake }` | optional booleans for the shore blend and floater wakes (§§ 3.1, 5.3), reported by `water.state` |
| `water.set_mode` | switch between swell and spectral waves on a plane or outline lake |
| `water.surface { at }` | answers the highest wet surface over each point (§ 4); each answer gains `depth_m`, `shore_m`, `breaking`, `shore_foam` |
| `water.raycast` | nearest hit over all bodies (§ 4); the hit gains `depth_m`, `breaking` and `shore_foam` (not `shore_m`, which ADR-1828's text listed: read it from `water.surface` at the hit point; ADR-5817) |
| `water.floaters { entity? }` | new: each floater's entity, `points` (the sphere count), submerged fraction and volume, force, torque, wet points (from `FloaterState`). A `HullFloater` (ADR-16720) is listed too: `hull` is `null` or `{ vertices, triangles, problem }`, `points` is 0 without spheres |
| `water.hull_floaters`, `water.floaters`, `physics.aero_shell` | `owner` and `problem` identify the choice in § 5.4 and flag `multiple_buoyancy_models` |
| `water.floater_compare { entity }` | paired trials from § 5.4, tolerances and `within_bounds` |

Existing reads retain `F0002` and `F0003`. Comparison errors are
`floater_compare_entity`, `floater_compare_hull`, `floater_compare_mass` and
`floater_compare_trial` (see the water guide).

## 7. Determinism

The bake is a fixed-order pure function (§ 2.1). Shoaling is a pure function of the depth and the
wave. `float_forces` is pure. Within a fixed tick, `apply_hull_buoyancy` and then
`apply_buoyancy` read the same wake history. The sphere pass collects emissions while
computing forces. After the last query it appends those emissions in entity and point-index
order. No body samples another body's new wake until the next tick. Iteration order
cannot affect a result (ADR-5817, ADR-17351). Replaying the same steps produces
bit-identical poses (test § 8). The water clock is the tick.

Checkpoint a mixed scene between fixed steps. Save the physics world and the
water clock, wake field, trails, floater states, external forces and each
`AeroShellState::snapshot()`. Restore them together on the same bodies and
replay the same water inputs. The shell snapshot retains the last samples and
gravity for inspection before the next update. On resumption the bridge
recognizes a persistent force left by the discarded step so it cannot become
an extra host force. Compare the per-step water input digest, solver hash,
poses and velocities, including the first step after the restore.

## 8. Tests and acceptance

- Shore: the EDT matches a brute-force distance on random masks (exact); a sloped beach puts the
  zero crossing at the analytic shoreline within half a texel; a bowl lake is wet inside, dry
  outside; bytes round-trip; a wrong version is refused; the cell is raised to fit the cap.
- Shoaling: `Ks → 1` in deep water and continuous at the deep cut (within 1e-4); `Ks` is positive; the breaking cap holds at
  every depth; the scale is 0 on land; a shoaled swell's CPU surface stays continuous across the
  shoreline; constants pinned between Rust and WGSL.
- World query: highest body wins; a terrain plane over a hilltop answers nothing with the field and
  answers the level without it (switch); ribbons and level planes answer as before.
- Floating: a sphere of half the water's density floats with its center on the level; a box of
  density ρ_b settles at the Archimedes draft `ρ_b / ρ · height` within a fifth of a sphere layer (5 cm on a 1 m cube of 4³ spheres); a tilted box gets a
  righting torque; a floater in a stream drifts downstream; with rapier (regia_physics) a dynamic
  sphere settles at the level and two identical runs are bit-identical.
- Exact hulls (ADR-16720): cut volumes and centroids equal closed forms, and the two sides of a cut
  add up to the hull; with rapier a tilted box and a tilted V hull come to rest upright within
  1 mm of `ρ_b / ρ · h` and `h · sqrt(ρ_b / ρ)`; two runs are bit-identical. The sphere floaters'
  force and pose bits are pinned (`buoyancy_floater_bits`).
- Frame (lavapipe): a swell plane with a shore field renders, is hash-stable per tick, and shows
  no displacement over dry texels; the GPU vertex probe with a field equals the CPU mirror within
  1 mm. Frame cost: the water pass with and without the field, measured in the example
  `water_shore_cost` on lavapipe (correctness only); the RTX numbers are the lead's.

## 9. Platforms and budget

- The vertex and fragment stages use unfiltered `textureLoad` on an `Rgba32Float` array.
  Each texel holds depth, distance, travel time and a heading angle. The sign bit of zero
  distinguishes a missing heading from a ray traveling along +x. No filterable-float feature
  or storage texture is required.
- Up to four fields share the largest layer dimensions. A 1024² layer takes 16 MiB.
  Four taps give a vertex its bed and the phase and slope gradients. Fragment shading also
  samples the rest depth, foam band and caustics mask. The wake and shore uniform is
  8400 bytes for 256 patches and the 13-row header.
- Each floater has at most 64 spheres and five queries per sphere per fixed step. Each
  displaced plane query may require eight Newton iterations. For historical comparison,
  `water_shore_cost` measured 64–71 ms per 1024² bake and 4.9 ms per step without a
  field for 100 floaters of eight spheres on a 20-wave sea on one loaded core. A field
  added 0.5 ms in deep water and 2.8 ms on the beach. Those measurements used one tap
  per sphere. Use the example with the intended scene density to budget the five taps.
- Low leaves the shore texture unbound and draws unshoaled waves. CPU queries keep
  the authored bake by default. When `queries_follow_tier` is enabled they skip the
  field on bodies drawn at Low, including per-body overrides.

## 10. Out of scope

The FFT ocean is specified in `docs/specs/water-ocean.md`. Full wave reflection,
a resolved breaking flow and a two-way hull fluid solver are outside this model, and
a run-up/swash simulation stays parked (ADR-12195). The tapered Hunt envelope in
§ 3.1 is a height cap with no second time integrator (ADR-17351), not that simulation.

## 11. References

Felzenszwalb, Huttenlocher, "Distance Transforms of Sampled Functions", Theory of Computing 8
(2012); Dean, Dalrymple, *Water Wave Mechanics for Engineers and Scientists* (1991), ch. 4
(shoaling coefficient from energy flux); McCowan, "On the highest wave of permanent type" (1894),
breaking index 0.78; Archimedes, *On Floating Bodies*; Tessendorf, "Simulating Ocean Water" (2001)
for the FFT note.
