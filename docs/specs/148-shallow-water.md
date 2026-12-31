# 148 — Shallow water: flow, flooding and draining near shores

Status: proposed with ADR-16945, ADR-17028 (§ 12), ADR-16882 (§ 13) and ADR-17146 (§ 14). Extends `docs/specs/water.md`, `87-water-finish.md` and `water-ocean.md`. Crate:
`regia_terrain::shallow_water`. Agent page: `book/agents/water-shallow.md`. Sections 1 to 11 are the solver core,
§ 12 its coupling to the world, § 13 the drawing and § 14 suspended sediment.

## 1. Purpose

Water near a shore is drawn today as a level sheet with animated edges. The swash (ADR-16505) moves the waterline up
and down a beach, but nothing carries water around a rock, fills a pool or drains a flooded street. This tier adds a
height-field flow solver: water on uneven ground, in a square window around the camera.

**It is a visual tier, local to each machine.** It is not lockstep, not replicated, not saved and never read by the
deterministic simulation. Two machines may show different water. Gameplay that needs an answer about water keeps
using `water.surface` (spec 87 § 6). The type docs repeat this.

It is **off by default**. While it is off it creates no buffer, pipeline or texture and records no pass. A device that
cannot run it reports `unsupported` and keeps the water it has now.

## 2. Quantities and units

| Symbol | Meaning | Unit |
|---|---|---|
| `l` | cell side | m |
| `b` | ground height, relative to the window's datum (§ 5) | m |
| `d` | water depth, never negative | m |
| `η = b + d` | water surface | m |
| `q` | flow through a cell face per meter of face width | m²/s |
| `(u, v)` | mean velocity along world +X and +Z | m/s |
| `g` | 9.81 | m/s² |
| `n` | Manning roughness | s/m^(1/3) |
| `r` | source rate: depth added per second (negative removes) | m/s |

Each cell stores its ground, its depth and **four outflow fluxes** (left, right, top, bottom = −X, +X, −Z, +Z). An
outflow is zero or positive, and at most one of the two cells at a face has a non-zero one. The net flow through the
face between `i` and `i+1` is `q = right(i) − left(i+1)`.

## 3. One step

The method is the virtual-pipes model (O'Brien and Hodgins 1995; Mei, Decaudin and Hu 2007): neighboring columns are
joined by pipes, and the pressure difference between them accelerates the flow. Three parts follow the inertial form
of the shallow water equations from flood modeling, because they are what makes the pipes behave: the depth at a face
and the semi-implicit friction (Bates, Horritt and Fewtrell 2010), and the flux averaging that removes grid-scale
ringing (de Almeida, Bates, Freer and Souvignet 2012).

**Flux**, for each interior face with cells `i`, `j` along its axis and neighboring faces `q₋`, `q₊`:

1. Face depth `h = max(d_i − max(b_j − b_i, 0), d_j − max(b_i − b_j, 0), 0)`: the higher surface above the higher
   ground. A face with `h ≤ DRY` (0.1 mm) carries nothing, and the water stays in its cell, so the cutoff loses none.
2. `q* = θ q + (1 − θ)(q₋ + q₊)/2`, with `θ = 0.8`.
3. `q' = q* + dt g min(h, h_cap) ((b_i − b_j) + (d_i − d_j)) / l`. The differences are taken before the sum, so the
   ground's height does not eat the precision of the depth.
4. Friction: `q'' = q' / (1 + dt g n² |q'| / h^(7/3))`. Thin water is slowed most.
5. `|q''| ≤ h · C l / dt`: water moves at most `C` cells in a step.

**Scaling.** `K = min(1, d l / (dt Σ outflow))`, and all of a cell's outflows are multiplied by `K`. A cell never
gives more than it holds.

**Depth and velocity.** `d' = max(d + dt (Σ inflow − Σ outflow) / l + dt r, 0)`. The velocity is the mean of the two
face flows on each axis over the mean of the old and new depth, zero in a dry cell, and limited to `C l / dt`. It is a
derived field for the follow-ups. The solver does not read it.

What the model leaves out: the momentum carried by the flow itself (advection). There are no eddies behind a post and
no standing hydraulic jump, and a bore is smooth over a few cells.

## 4. Stability, substeps and the cap

The scheme is stable while `dt ≤ C l / √(g h)`, with `C = 0.5` (the two-dimensional limit is `1/√2`).

- `substeps = ceil(frame_dt √(g h_max) / (C l))`, at least 1 and at most `max_substeps` (default 8, range 1 to 32).
- `frame_dt` is limited to 1/20 s. A longer frame loses the rest of its time.
- `h_cap = (C l / dt)² / g` is the deepest water whose waves the step can carry. Below the cap `h_cap ≥ h_max` and
  the term changes nothing. When the cap is hit, deeper faces accelerate as if they were `h_cap` deep: waves there run
  slower than they should, and the result stays finite. **The water slows down. It never blows up.**
- Two counters report it: `capped_frames` (frames that wanted more substeps than allowed) and `limited_faces` (faces
  held by step 3 or step 5, counted once per cell side and substep).

On the GPU `h_max` comes from an asynchronous readback of an earlier frame, times 1.25. It may be a few frames late,
which is safe because the cap in the shader does not depend on it.

## 5. The window

- Square, `size` cells per side: a multiple of 16 from 32 to 1024, default 256. Cell side 0.1 to 8 m, default 0.5 m.
- It follows the camera in jumps of 8 whole cells, so cells keep their world position. The overlap of the old and new
  windows keeps its depth, velocity and flux **bit for bit**.
- An entering cell starts dry, or at `rest_level` when one is set: `d = max(rest_level − ground, 0)`. Water that
  leaves the window is forgotten.
- Heights are stored relative to a datum (the ground at the window's center when it was created), so a map far above
  zero keeps its precision.
- The ground is read through `SwashBedSource`, the seam the swash already uses. A changed ground keeps each cell's
  depth: raising the ground lifts the water on it. A terrain edit is read only inside its rectangle (§ 12.1).

## 6. Borders

Each side has its own rule. The outflow slot of a cell side on the window's border is signed: negative is inflow.

| Rule | Flow through the border | Use |
|---|---|---|
| `closed` | 0 | a wall |
| `open` (default) | the flow one face inside, carried out at the wave speed, blended 3:1 with the border cell's own slope-driven flow; never inward | water leaves and does not come back |
| `level` | `√(g h) (d − (level − b))`, inward when the level is higher | a sea or a lake outside the window |
| sea (§ 12.2) | `u h + √(g h) (d − (sea − b))`, where `u` is the sea's outward velocity | the ocean and its tide; takes the place of the side's own rule where the sea covers the border cell |

An open border is one-way, so a lake that touches it slowly loses what its waves push over. A lake that should stay
uses `level`.

## 7. Sources

Up to 16, each with a rate per area: `rain` (every cell), `spring` and `drain` (a disc with a center and radius). A
drain takes no more than the cell holds.

## 8. Buffers and the exchange with other systems

| Buffer | Per cell | Content |
|---|---|---|
| `cells` ×2 | 16 B | ground, depth, u, v (`f32`) |
| `flux` ×2 | 16 B | left, right, top, bottom outflow (`f32`) |
| `ground` | 8 B | ground upload and seepage rate (`f32`) |

That is 72 bytes per cell: 4.5 MiB for 256² and 18 MiB for 512², plus under 16 KiB of uniforms and counters. Reading
the surface back (§ 12.5, § 12.6) adds a copy of 16 bytes per cell while it is in use. The two
copies ping-pong. Compute only, at most four storage buffers per stage, no optional device feature.

Row stride is `size × 16` bytes, which is a multiple of 256, so `cells` can be copied to an `Rgba32Float` texture as
it is.

| Partner | Reads | Writes | State |
|---|---|---|---|
| Terrain | — | ground through `SwashBedSource` | this spec |
| Terrain edits, tide, ocean, swash | — | ground region, sea level, height and flow at the border | § 12 |
| Visual query, wetness masks | `cells`, a few frames old | — | § 12 |
| Drawing | `cells` (surface, depth, velocity) | — | § 13 |
| Sediment | `cells` (velocity, ground, depth) | visual offset and optical load | § 14 |

`ShallowWaterGpu::cells_buffer()` and `ShallowWaterGpu::window()` are the two calls a follow-up starts from.

## 9. Budget

| Window | Memory | GPU time target, desktop card, 2 substeps |
|---|---|---|
| 256², 0.5 m | 4.5 MiB | ≤ 0.10 ms |
| 512², 0.5 m | 18 MiB | ≤ 0.35 ms |

Measured with `cargo run --release -p regia_terrain --example shallow_water_cost`, which times the compute pass with GPU
timestamps. Median of 200 frames on an RTX 5080 (Vulkan, driver 620.85.02), in milliseconds per frame:

| Window | 1 substep | 2 | 4 | 8 |
|---|---|---|---|---|
| 256² | 0.003 | 0.008 | 0.018 | 0.039 |
| 512² | 0.015 | 0.027 | 0.052 | 0.100 |

The drawing (§ 13) of a 256² window with a shore that fills the picture, maps and draw together, median of 40 frames on an
RTX 5080 (Vulkan, `shallow_water_draw` test `full_screen_shore_gpu_time`). It has 65,536 cells in view, 107,264 triangles and
3.0 MiB of maps:

| Picture | GPU time |
|---|---|
| 1920 × 1080 | 0.52 ms |
| 2560 × 1440 | 0.71 ms |

## 10. Tests

| Test | Bound |
|---|---|
| `lake_at_rest_stays_at_rest` | 10,000 steps over uneven ground: surface within 0.1 mm, speed under 1 mm/s; CPU and GPU |
| `closed_basin_keeps_volume` | 10,000 steps: 0.01 % CPU, 0.1 % GPU |
| `depth_is_never_negative` | seeded terrains, every step |
| `basin_oscillation_period_matches_theory` | `2L/√(g h)` within 5 % at three depths |
| `dam_break_front_is_monotone_and_symmetric` | the front never retreats; mirror images are bit-equal; behind the front the depth rises outward by at most 10 % of the dam |
| `water_runs_downhill_and_fills_a_pit_to_its_rim` | pit surface within 5 cm of the rim |
| `open_border_lets_water_out_without_reflection` | at least 95 % of a pulse's height leaves |
| `stability_cap_slows_and_counts` | 30 m drop: finite, volume kept, counters above zero |
| `gpu_matches_cpu_reference` | 200 steps: depth within 1 mm |
| `window_scroll_keeps_the_overlap_bit_equal` | bit equality, CPU and GPU |
| `switch_off_creates_nothing` | no state resource content and no GPU memory |

The coupling, in `tests/shallow_water_coupling.rs`:

| Test | Bound |
|---|---|
| `dug_hole_below_sea_level_floods` | through the sand and over the rim: within 3 cm of the sea |
| `hole_above_the_tide_stays_dry` | no water in any cell of the pit |
| `falling_tide_drains_the_hole` | from over 0.7 m to under 1 mm |
| `trapped_pool_soaks_away` | the material's rate within 2 % |
| `volume_budget_closes` | sources, borders, sea, seepage, moves and storage within 0.5 % |
| `ground_raised_under_water_keeps_volume` | 1e-5 at the edit, 1e-4 after the water settles |
| `ocean_border_has_no_step` | a wave of 0.1 m passes: under 1 cm where the surfaces meet and from cell to cell |
| `swash_and_shallow_never_own_the_same_cell` | one owner at 40,000 points, switch on and off |
| `wet_mask_follows_the_retreat`, `sand_angle_uses_it` | left sand stays wet, dries later, and slumps at another angle |
| `edit_updates_only_its_rectangle` | no cell outside changes |
| `gpu_coupling_matches_the_cpu_reference` | 200 frames with everything on: depth within 2 mm |
| `buoyancy_never_reads_the_shallow_tier` (`regia_framework`) | equal simulation hash, switch on and off |

The drawing, in `tests/shallow_water_draw.rs`:

| Test | Bound |
|---|---|
| `switch_off_frame_is_bit_equal` | equal bytes before, and after the window was drawn and switched off |
| `flat_shallow_patch_matches_a_flat_water_body` | mean FLIP under 0.02; level and depth within 2 mm |
| `ocean_seam_is_not_visible` | gradient across the strip against the open sea beside it, three sun angles |
| `waterline_moves_less_than_a_cell_per_step` | under 0.45 m a step on a slow tide; a held view keeps still |
| `foam_follows_the_flow_direction` | the foam's center moves along the flow |
| `motion_vectors_match_moving_surface` | against the projected motion: a rising surface and a flow |
| `drawing_creates_no_pipeline_during_play` | the count stays after switching on |
| `a_pool_above_the_sea_is_drawn_and_dry_ground_is_not` | pool and sand pixels |

## 11. Platforms, and what it does not do

WebGPU baseline compute, so Vulkan, DX12 and Metal run the same shader, on desktop, Android and iOS. A device without
compute shaders, four storage buffers per stage or a large enough storage binding reports `unsupported`.

It does not do: breaking or overturning waves, splashes, eddies, buoyancy on this surface, saving, replication, a
deterministic variant, or more than one window. The sediment layer shares these limits.

## 12. Coupling

`ShallowWaterConfig::coupling` holds one switch per partner. Only `ground` is on by default.

### 12.1 Ground in (`ground`)

`TerrainHeightsChanged` gives the rectangle of an edit: a dig, a crater, a slump, a footprint. Only the cells inside it,
widened by one terrain sample, read their ground again. Each keeps its depth, so the volume does not change, and the
flow then levels the surface. A terrain that changed without a rectangle is read everywhere.

### 12.2 Sea in (`sea`, `sea_sides`, `sea_level`, `strip_cells`)

- The **still level** is `sea_level`, or else the level of the terrain's water plane. It is the tide: move it and the
  water follows. There is no other tide state.
- The sea's height and velocity are read at 65 points along the outer and the inner edge of the strip on each side, from
  the water that is drawn there (`WaterQuery`), or from the swash's incoming wave (§ 12.4).
- Where the sea covers a border cell, the border follows the sea row of § 6. Elsewhere the side keeps its own rule.
- In the strip each cell takes a share `1 − tanh(4 i / n)` of the sea's surface per 1/60 s, for ring `i` of `n`.
- The first frame with a sea fills all ground below the still level. That includes a basin behind a dune: the window
  cannot know that no water ever reached it.

### 12.3 Seepage (`soak`, `soak_rate`, `soak_layers`)

`Δd = k dt clamp(level − η, −L, L) / L` with `L = 0.25 m`, never below a depth of zero. It is Darcy's law with a path of
fixed length and the sea's still level as the water table. The same rule fills a hole through its bed and lets a pool
above the tide soak away. Without a sea level the water table is far down and water always leaves at the full rate `k`.

`k` is given per terrain layer by name, 0 to 0.05 m/s, and blended by the layer weights. The default is 2e-4 m/s, a
medium sand. Water does not flow sideways through the ground and rain does not raise the water table.

### 12.4 Swash (`own_shore`)

One owner per place. On: the window owns its bounds, the swash is not drawn there, and the strip's incoming wave feeds
the window's border where the strip lies on it. Off: the swash keeps its strip, and the window writes no wetness there.
`shore_owner(x, z, ..)` is the one place that decides.

### 12.5 Wetness out (`wetness`, `sand_angle`)

About four times a second of water time a copy of `cells` comes back without a stall. Covered ground gets wet and bare
ground dries, by the rule of the wave wetness. `wetness` writes the present `WetnessMask`; without one the window
provides its own, which moves with it. `sand_angle` writes the `SandWetnessMask` that the next slump uses. It changes
terrain edits, so it must stay off in a lockstep or networked host. The mask of the swash is never written.

The masks are stepped on the CPU, and the time grows with the cells: use windows up to 512² with them.

### 12.6 Query (`query`)

`VisualWaterQuery` answers from the window's last copy and falls back to `WaterQuery`. Buoyancy, `water.surface` and all
gameplay use `WaterQuery`, which never reads the window.

### 12.7 Bodies (`bodies`)

Up to 16 upright cylinders (`ShallowDiscs`). A face inside one takes on the body's velocity with a time constant of
0.1 s where the water reaches above the body's underside. The push is visual and nothing acts back on the body.

### 12.8 Budget

The solver sums, in cubic meters since the window was filled: sources, borders, sea strip, seepage, and what entered or
left when the window moved. `ShallowBudget::error` is the stored volume minus the start and those entries.

## 13. Drawing

`shallow_water/draw.rs` draws the window while it owns the shore (`own_shore`, § 12.4). There is no second water
material: the window's surface runs the water bodies' own fragment code with the look of one of the bodies.

### 13.1 One shader, three more entries

`flowing_source` builds the module from `water_body.wgsl` and `shallow_water_draw.wgsl`. It turns the two surface entries
of the first into functions, adds the flowing water's slope and foam at one marked line (`@shallow-carry`), and
appends the second, which holds the new entries:

- `fs_shallow` shades the window.
- `fs_shallow_bank` shades the wet ground beside its water (§ 13.3).
- `fs_shared` shades every other body and gives way to the window.

The base shader has only the mark, a comment. While the window is not drawn, the base pipelines run as before and
nothing of this section exists: no texture, buffer, pipeline or pass. A text that the build expects and does not find is
an error, not a silent difference.

The window borrows the **look, optics and waves** of the flat body beside it: the sea if there is one, then the body
nearest to the sea's still level. A body more than 1 m from that level is another lake: it is drawn as before. Without
any water body nothing is drawn.

### 13.2 Maps

After each solver frame one compute pass turns `cells` into two textures, texel for cell:

| Map | Format | Content |
|---|---|---|
| surface | `Rgba32Float` | height above the datum, signed depth, velocity X and Z |
| detail | `Rgba16Float` | slope X and Z, foam density, distance to the water beside dry ground (cells, 0 to 3) or negative optical load in water |

There are two of each, for this frame and the last one: 48 bytes per cell, 3 MiB for 256². They also keep the draw off
the solver's storage buffers.

### 13.3 The waterline

A dry cell within three cells of water takes the level of that water, weighted by `1 / distance²`. Its depth is then
negative: how far its ground stands above the water. The depth, interpolated between the cell centers, passes through
zero inside a cell, and the waterline is that zero. It moves in proportion to the depth and never jumps from cell to
cell. A cell changes between "dry" and "wet" smoothly from 0.1 mm to 1 cm, and the water's cover rises over its first
4 mm. The soft shoreline over the first 12 cm is the bodies' own; a wider fade here would show a light line of dry
ground between the wet band and the water.

The wet band on the ground above the waterline is the bodies' own (`wet_height`, `wet_darkening`). Its height is measured
from the level of the water beside the ground that is seen, taken where the view ray meets that level, which is the
point a flat body shades. Three cells from the water the level ends, and on a gentle beach the band could be wider than
that. It fades by its distance from the waterline, from 70 % of these three cells to their end, so its border follows the
waterline and not the cells that get wet. The map pass finds that distance per dry cell: over the wet cells in reach, the
least of `max(far · rise / (rise + depth), far − full)`, with `far` the way to the wet cell, `rise` the height of this
ground above its water and `full` how far it has filled (0 to 1). The first term is the waterline of a straight slope; the
second holds for low ground the water has not reached yet, and has no jump when a cell gets wet. Where the drawn surface
ends on dry ground it lies on the ground, so the signed depth decides there what is ground, not which one is in front.

The band is a draw of its own, one triangle over the picture before the window's mesh. It needs only the ground in the
pixel. The mesh cannot draw it: below the ground a view ray can meet the mesh several times, the water pass has no
depth test between surfaces, and each layer would darken the ground again. Under water the band goes on and fades over
the first centimeter of depth, so a film of a few millimeters looks like wet ground and not like dry ground.

### 13.4 The seam

With `r` the way into the window in widths of the strip (`strip_cells`):

| `r` | Shape | Cover of the window |
|---|---|---|
| 0 to 0.25 | the sea's own surface | rises from 0 to 1 |
| 0.25 to 1 | bends from the sea's surface to the flowing water | 1 |

So the two are the same surface while both can be seen. The bodies are drawn first. For a cover `s` and a water color
with alpha `a`, a body's color is scaled by `(1 − s) / (1 − a s)`; with the window's `s` over it, the sum is the color and
the alpha of one surface, not of two layers of water. The swash strip gives way by the same cover.

### 13.5 Foam and ripples

- **Foam** is a density that rides the water: a texel reads the last map upstream of its velocity. It is made where the
  flow is near critical (Froude number 0.7 to 1.3 and above) and where flows run into each other, and it fades with a time
  constant of 2.5 s. The foam's look is the bodies' own.
- **Ripples** are the bodies' two-phase flow map, given the local velocity. Two copies move with the water, half a period
  apart, and each is faded out when it starts again, so the pattern never stretches for long.

### 13.6 Mesh and detail

The vertex shader makes the mesh from the surface map: chunks of 16 × 16 cells, culled against the view. Quads are one
cell wide up to 120 cells from the eye, two up to 240, then four. The Low tier halves both distances. On an edge toward
a coarser chunk the vertices lie on that chunk's straight side, so there is no crack.

### 13.7 Depth, motion and time

- The window takes part in the published water surface, which fog, reflections and other layers read, with its own
  height and with the cover at one half as the border.
- `WaterRenderer::record_shallow_motion` writes the water's screen motion (previous minus current position in uv): a
  point goes back along the flow by one map, and its height comes from the last map. The engine draws water after the
  temporal resolve, so no engine pass reads it yet.
- The maps and the draw have one GPU time, measured with `gpu_timing`, in `ShallowDrawStats::gpu_ms`. In the frame report
  the draw is part of `water_ms` (`100-water-extras.md` § 5).
- All pipelines of a color format and of the published surface are built when the drawing is switched on. The motion
  pipeline is built at its first use.

### 13.8 Limits

- The underwater view asks the bodies for the surface. A pool above the sea needs a body at its level to show underwater fog.
- Bodies under the window keep their vertex cost. Their pixels are dropped early.
- The sea's own waves count as standing still over one frame in the motion.
- Caustics and shafts follow the bodies' ripple tile; the flowing water's slope does not focus light.

## 14. Sediment

`ShallowWaterConfig::sediment.enabled` defaults to false independently of the solver. The CPU reference
and GPU pass read each completed water substep. Neither writes water, terrain, collision, navigation or
gameplay state. The offset belongs to the visual window. It disappears when that layer is switched off.

### 14.1 Transport and exchange

For prescribed flow, `SedimentSim` uses the same grid limits as the water solver. Its datum must be
finite and both upper grid bounds must fit in signed 32-bit cell coordinates. Supply a positive,
finite step in seconds and one finite `[ground above datum, depth, u, v]` tuple per cell in row order.
Depth may be zero. A malformed field or a negative depth leaves the entire layer unchanged.

Each cell holds four floats in meters of equivalent solid thickness. The two alternating copies store
suspended material, signed bed exchange, displayed offset and a signed balance from discarded cells.
One float per cell stores pickup mobility. This adds 36 bytes per cell and two parameter blocks. The
background surface copy, requested at most four times per simulated second, includes 16 additional
bytes per cell for sediment. When the layer is disabled it allocates none of these buffers.

For suspended thickness `S`, send the signed face amounts
`(u,v) × S × min(dt/l, 0.9 / max(|u|+|v|, 1e-8))` to the neighbors in the respective directions.
Each receiver evaluates the same expression at its four neighbors. Dry cells send nothing. Sediment
stays inside the window at the edges, including open water borders. On scroll, overlap moves with the
water and incoming cells start clear. Add the signed bed exchange plus suspension of outgoing cells
to the discarded balance, which stays at its storage index.

Take the negative centered gradient of ground dotted with the unit flow direction as the downhill
grade. The tilt factor is `max(0, 0.12 + grade/sqrt(1 + grade²))`. The drive is speed above 0.04 m/s times
tilt plus 0.3 times stirring speed. Take the strongest submerged disc speed, capped at 4 m/s and
weighted by `max(0, 1 - distance²/radius²)`. Use the body discs of § 12.7 and up to 16 one-step impulses
from cuts reported by § 12.1. Each cut covers its changed rectangle with a disc. Its speed is
`sqrt(2 × gravity × maximum cut depth)` before the cap.

Carrying thickness is `min(0.1 × depth, capacity × drive × clamp(depth / 0.25, 0, 1))`. Approach it
by the fraction `1 - exp(-rate × dt)` using the pickup rate for a deficit and the settling rate for
excess. Multiply pickup by 1 on sand, 0.25 on soil and 0 on rock. A named material on the strongest
terrain layer overrides the fallback material. Dry cells drop everything. Limit pickup to the remaining
visible cut allowance. Subtract the signed change in suspension from bed exchange. Reduce the visible
offset by exponential relaxation toward zero, subtract the same change, then clamp to ±0.1 m.
A zero relaxation rate keeps cuts and deposits until later exchange or a window move.

### 14.2 Accounting and drawing

Multiply the sums by cell area to get cubic meters. Count positive net bed exchange as dropped and
the magnitude of negative exchange as removed. The sum `suspended + dropped + exported - removed`
starts at zero. The target error relative to removed volume after 10,000 steps is at most 0.01% on
the CPU and 0.5% on the GPU. Capping and relaxing the picture leave this balance unchanged.

The map pass raises or lowers the pictured ground by the offset and adjusts water depth while
preserving the free surface. Dry cuts stay dry. The optical load is
`clamp(turbidity × S / max(depth, 0.01), 0, 4)`. It shares the bank-distance channel in § 13.2.
Fade the load out over the sea strip. Add the load times `SILT_ABSORB` and `SILT_SCATTER` to
the respective RGB coefficients of the shaded column, including transmission and the underside.
The underwater body pass samples four points along the view ray. The separate underwater medium
uses the latest paired water and sediment copy at the camera, with the same fade across the strip.
A deposit that leaves at most 0.1 mm of pictured water contributes no camera haze. Clear columns
keep their original optics. Enabling sediment on a running window prepares the fog pipelines for
its known color formats before the camera dives.

### 14.3 Inspection and baking

`water.shallow_set` takes a partial `sediment` block. `water.shallow_state` reports the latest balance
and can wait for a fresh readback. `water.shallow_sediment_bake` requires a positive cap no greater
than 0.1 m. Sample the offset at terrain vertices in the overlap, limit each change to the cap and
record one undoable height stroke on the sampled terrain. Reject a patch above the undo sample limit.
Check the final composed heights when writing a terrain edit layer. A successful change clears the
local layer. The authored edit returns to the solver through § 12.1. See the agent page for examples.

Run `beach_lab --headless --sediment` for the creek plates and the solid balance. The
`shallow_water_cost` example with `--sediment` compares matched spring-fed GPU steps with and
without the layer, using median timestamp differences. The acceptance controls are in
`shallow_water_sediment`, `shallow_water_draw` and `buoyancy_shallow_water`.

## 15. Sources

- O. Šťava et al., "Interactive Terrain Modeling Using Hydraulic Erosion", 2008.

- J. F. O'Brien and J. K. Hodgins, "Dynamic Simulation of Splashing Fluids", Computer Animation 1995.
- X. Mei, P. Decaudin and B.-G. Hu, "Fast Hydraulic Erosion Simulation and Visualization on GPU", Pacific Graphics
  2007.
- P. D. Bates, M. S. Horritt and T. J. Fewtrell, "A simple inertial formulation of the shallow water equations for
  efficient two-dimensional flood inundation modelling", Journal of Hydrology 387, 2010.
- G. A. M. de Almeida, P. Bates, J. E. Freer and M. Souvignet, "Improving the stability of a simple formulation of the
  shallow water equations for 2-D flood modeling", Water Resources Research 48, 2012.
- I. Orlanski, "A simple boundary condition for unbounded hyperbolic flows", Journal of Computational Physics 21,
  1976 (the open border).
- R. A. Flather, "A tidal model of the northwest European continental shelf", 1976 (the level border).
- H. C. Davies, "A lateral boundary formulation for multi-level prediction models", Quarterly Journal of the Royal
  Meteorological Society 102, 1976, and E. A. Martinsen and H. Engedahl, "Implementation and testing of a lateral
  boundary scheme as an open boundary condition in a barotropic ocean model", Coastal Engineering 11, 1987 (the strip).
- H. Darcy, *Les fontaines publiques de la ville de Dijon*, 1856 (seepage).
- P. Angot, C.-H. Bruneau and P. Fabrie, "A penalization method to take into account obstacles in incompressible viscous
  flows", Numerische Mathematik 81, 1999 (bodies).
- J. J. Stoker, *Water Waves*, 1957 (basin oscillation and dam break).
- J. Stam, "Stable Fluids", SIGGRAPH 1999 (foam carried by reading upstream).
- A. Vlachos, "Water Flow in Portal 2", SIGGRAPH 2010 course "Advances in Real-Time Rendering in 3D Graphics and Games"
  (two-phase flow map).
- T. Porter and T. Duff, "Compositing Digital Images", SIGGRAPH 1984 (the seam's cover).
