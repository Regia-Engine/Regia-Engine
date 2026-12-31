# Terrain grass (dense ground cover)

A map's grass comes from its `.grass.ron` (format v1, `docs/formats/grass-ron.md`, ADR-1400):
classes of grass, each with density rules (the terrain layers it grows on, slope and altitude
bands, a density map, patchiness noise, exclusion paths: the scatter vocabulary), a blade shape
(blades per clump, height, width, lean, bend), stem and green-shoot colours, a range, shadows
and sway. The host bakes a mask from the map once (`GrassMask::build`), binds a `GrassLayer` to
the terrain draw, and the GPU grows clumps of real tapered blades around the camera every frame:
no alpha-tested cards. Two renders of the same frame are byte-identical.

Presets: `GrassClass::winter_dead()` (matted straw-coloured stems 25–55 cm, about one blade in
eight a short green shoot, still air) and `GrassClass::summer()` (upright green blades with dry
tips, a light sway).

## Check what is on screen

`terrain.grass` returns the request in effect and the last frame's report:

```json
{ "request": { "enabled": true, "quality": null, "density_scale": 1.0, "range_scale": 1.0,
               "shadows": true, "grounding": null, "sway_scale": 1.0, "debug_view": 0,
               "far_tint": null },
  "report": { "installed": true, "drawing": true, "quality": "high", "quality_auto": true,
              "classes": ["dead_grass"], "patches": 412, "patches_per_level": [180, 96, 70, 48, 18],
              "camera_patches": 260, "shadow_patches": 41, "candidates": 412000,
              "max_instances": 393216, "range_m": 250.0, "shadow_m": 25.0, "shadow_cascades": 1,
              "mask_side": 2048, "mask_generation": 1, "time_s": 0.0, "frames": 120,
              "shadow_sway_cascades": 0, "dynamic_boxes": 0,
              "surface_weather": false, "weather_frames": 0, "subsurface": false, "grounding": false,
              "far_tint": false, "far_tint_supported": true } }
```

`shadow_sway_cascades` and `dynamic_boxes` are the grass on the dynamic-caster shadow class
(`book/agents/foliage-wind.md`): once the clock runs, the cascades whose grass shadow sways and
the boxes it reported. `quality: null` in the request means the tier follows the render profile (`quality_auto` in the
report). `candidates` is what the GPU walks; the drawn clumps are the ones the density law and
the mask keep. `installed: false` means no frame has been prepared with the layer yet.

### The grass at a point

`terrain.grass_at` answers from the `GrassCoverMap` resource (ADR-16717), a CPU copy of the mask that gameplay
reads. It never reads the GPU, so a headless server answers the same as a client:

```json
terrain.grass_at { "x": 12.5, "z": -40.0 }
→ { "on_map": true, "density": 0.8, "height": 0.42, "class": "summer_grass" }
```

`density` is 0..1 of the class's full density and `height` its mean blade height in meters, both of the densest
class at the point (the first in the set on a tie). Bare ground answers 0, 0 and `null`; so does a point off the map,
with `on_map: false`. The answer is the mask's own texel, not a blend, and it leaves out what only the renderer
knows: the tier, `density_scale`, trampling and sway.

The host opts in after it bakes the mask:

```rust,wrap
# use regia::prelude::*;
# use regia_terrain::{GrassMask, GrassSet, TerrainMap};
# let app: &mut App = todo!();
# let (set, mask, map): (GrassSet, GrassMask, TerrainMap) = todo!();
app.insert_resource(mask.cover_map(&set, &map)?);
```

The same resource lets tall grass hide targets from AI agents: `ai.grass_sight` in
[AI perception](ai-perception.md#grass-as-cover). `terrain.set_grass`'s `clear` edits the map in the same call.
`TerrainGrassHandle::scale_density` and `replace_mask` do not: they apply on a render frame, so a host that calls them
itself also calls `GrassCoverMap::scale_density` or replaces the resource, in a fixed step if the simulation must stay
deterministic. A biome re-bake (`GrassRebake`) rebuilds a map that is there. The mask bake can round a texel
differently on two platforms, so peers that must agree bit for bit share one copy of the map.

### Wet and snowy blades

On a wet, snowy or rainy frame (`render.set_surface_weather`, `render.set_weather`; see
[Rain, snow, wet surfaces](weather-precipitation.md)) the colour pass draws the blades with a
surface-weather variant (spec 99 § 6.4, grass stage 3, ADR-3249):

- wetness darkens and glosses a blade by the response of the ground layer under it: the albedo
  takes the ground's factor `1 - 0.5 φ w` (φ the layer's porosity, `w` the wetness under open
  sky), and the film lowers the blade's roughness as it does the ground's. A sealed layer
  (`weather: Some((porosity: Some(0.0)))`) glosses its blades without darkening them;
- snow whitens the upper third of each blade by `0.7 σ` (σ the snow cover times the layer's
  `snow` amount), on ground flat enough to hold snow. A layer with `snow: 0.0` keeps green blades;
- the rain's extinction reaches the blades as it reaches the ground;
- under a roof (the occlusion view) blades stay dry, like the ground under them.

`report.surface_weather` is true on the frames drawn with the variant, and `weather_frames` counts
them. A dry frame keeps the dry pipeline and its bytes, and compiles nothing. The variant is built on
the first wet frame, or before it by the weather warm (`effects.surface` in `config/weather.ron`, or
`set_warm_surface_weather`). The blades still sway in the wind: only the colour changes.

## Tiers

| Tier | Profile | Range | Full density to | Shadows | Notes |
|---|---|---|---|---|---|
| `ultra` | Desktop Ultra, offline renders | 600 m (each class caps it; the presets 300 m) | 40 m | 40 m, 2 cascades | 16 blades, 4 segments near |
| `high` | Desktop High | 250 m | 25 m | 25 m, 1 cascade | |
| `medium` | — | 150 m | 16 m | none | |
| `low` | Desktop Low, Steam Deck | 70 m | 10 m | none | 5 blades, 3 segments; optional [grounding](#grounding-on-the-low-tier) |
| `minimal` | Mobile Low and High | 30 m | 6 m | none | the cheap fallback: two single-segment blades per clump |
| `off` | — | — | — | — | nothing drawn |

Past the full-density distance the clump density falls as `(full / d)²` (the clumps per screen
area stay constant), times a linear fade to 0 over the last 15 % of the range and the blades widen to keep the cover; past the range the terrain's own
grass layer carries the look, or the field itself with the far tint below. Clumps shrink into the ground as they thin out, so nothing pops,
and patch edges never show.

## Toggle and compare

`terrain.set_grass` takes any of `enabled`, `quality` (a tier or `"auto"`), `density_scale`
(0..1), `range_scale` (0.1..4), `shadows`, `grounding` (`true`, `false` or `"auto"`), `sway_scale` (0..4; 0 is still air), `debug_view`
(0 shaded, 1 geometry LOD: near red, mid green, far blue; 2 patch level; 3 fade; 4 the foliage
transmission through each blade toward the sun, raw linear RGB, see below), `far_tint` (a boolean, or
`"auto"` for the tier's choice, see below) and
`clear: { at: [x, z], radius, factor }` (scales the density in a disc; factor 0, the default,
clears it: a burnt patch, a crater). `clear.at` must be two finite numbers that fit in `f32`;
otherwise the call is `F0002` and nothing in that call is applied. It returns `{ before, after }` and applies on the next frame.

1. `seeing.screenshot` (target `"offscreen"`) → `on.png`
2. `terrain.set_grass { "enabled": false }`, `play.step`, `seeing.screenshot` → `off.png`
3. `seeing.compare_images` on the two; set `enabled` back to `true`.

`{ "enabled": false }` and the `off` tier render the frame byte-identical to a terrain without
grass. A/B the shadows the same way with `{ "shadows": false }`, the fallback with
`{ "quality": "minimal" }`.

## Load a grass set

`terrain.set_grass` tunes how the field is drawn; the classes themselves (where they grow, blade shape,
colors) come from a `.grass.ron` document (`docs/formats/grass-ron.md`). Two methods let a tool edit one
against the running scene:

- `terrain.grass_set` returns the set in effect: `{ ron, classes, terrain_layers, pending, sets_loaded,
  sets_refused, last_error }`. `ron` is text you can edit and pass back. `pending` names the classes of a loaded
  set the layer has not taken yet, else `null`. `terrain_layers` is the drawn terrain's material layer count,
  `null` before the first frame.
- `terrain.load_grass_set { ron, dry_run? }` replaces every class. The layer bakes the new mask from the terrain
  it draws (heights, material layers, painted weights, holes), at the resolution of the mask in use, and draws the
  set on its next frame. The request of `terrain.set_grass` stays in effect. `dry_run: true` checks the document
  and loads nothing.

A document with mistakes is a result, not a protocol error: `ok` is `false`, nothing is queued, the field keeps
drawing what it drew, and `errors` lists every problem at once.

```json
terrain.load_grass_set { "ron": "..." }
→ { "ok": false, "dry_run": false, "queued": false, "error_count": 2, "errors": [
  { "reason": "grass_parameter", "class": "reed", "field": "density", "value": -4.0, "message": "..." },
  { "reason": "grass_invalid", "message": "..." } ] }
```

| `reason` | The document |
|---|---|
| `grass_ron` | does not parse. The parser stops at its first error, so this one is alone in the list. |
| `grass_version` | has a version this engine does not read (also alone). |
| `grass_parameter` | has a number out of range; the entry carries `class`, `field` and `value`. |
| `grass_density_map` | names a density map (`path`) the host has not loaded. |
| `grass_invalid` | breaks another rule: at most 8 classes, unique non-empty names, layers the terrain has, the limits below. |

To preview an edit:

1. `terrain.grass_set {}` → edit `ron`
2. `terrain.load_grass_set { "ron": "...", "dry_run": true }` until `ok` is `true`, then without `dry_run`
3. `play.step`, then `terrain.grass {}`: `report.classes` holds the new names; `seeing.screenshot` shows them
4. If the classes did not change, `last_error` of `terrain.grass_set` says why the bake refused the set. Before
   the first frame the layer count is unknown, so a layer index past the stack is only found there.

Limits: 256 KiB of text, and 4096 exclusion points and 4096 layer rules over all classes. The bake runs inside
one frame, so that frame is long on a large mask (about 0.3 s for two classes on a 2048² mask). Edits made to the old mask (`clear`, the density brush, craters)
are not carried over. A set with no classes is valid and draws no
grass. A loaded set lives in the running app only: save the text as the project's `.grass.ron` to
keep it. In code, `TerrainGrassHandle::load_set` takes the same request.

## The field past its blades: the far tint

`terrain.set_grass { "far_tint": true }` (off in every tier and preset; `GrassRequest::far_tint`,
`GrassBudget::far_tint`, ADR-16655) lets the ground carry the grass field where its blades thin out
and stop. A dry, green or flowering field then keeps its color to the horizon, and there is no ring
where the grass ends:

- the ground reads the grass set and the mask the blades grow from. Each class gives its mean blade
  color, blade area and roughness; the mask gives density, greenness, height and tint at the spot.
  `clear` and painted density show at any distance;
- up to the full-density distance the blades cover everything and nothing changes. Past it, the
  ground takes over the share of the field the blades no longer draw, so that both together cover
  the same part of the ground all the way. At a low view angle the field hides more of the ground,
  as blades do;
- a road decal still draws over it. A camera that draws no blades (a texture view) gets the whole
  field from the ground.

The report's `far_tint` says whether the last frame ran it, and `far_tint_supported` whether the
device can: it needs 48 sampled textures in the fragment stage, which phones and the minimum-spec
profile do not give. There the switch does nothing.

It costs one texture sample per class and ground pixel past the full-density distance, and a
mipped copy of the mask (at most 43 MiB for the set). Switching it swaps the ground's pipelines, so
switch it at a load or in settings, not per frame. Limits: bounced light still sees the bare
ground, and the ground does not show the light that shines through blades.

Compare:

1. `terrain.set_grass { "far_tint": false }`, `play.step`, `seeing.screenshot` → `near.png`
2. `terrain.set_grass { "far_tint": true }`, `play.step`, `seeing.screenshot` → `far.png`
3. `seeing.compare_images` on the two: only ground past the full-density distance differs.

## Grounding on the low tier

The `low` tier draws no grass shadows, so the ground between its blades is as bright as open
ground. Grounding dims that ground by the grass standing on it (ADR-16718): a map of the whole
terrain, built from the grass mask, holds how much light the grass over each texel stops (density
times height, by the same law that darkens the blades toward their roots). The sun is dimmed along
its slant through the grass, so a low sun darkens more; the sky's light is dimmed evenly. Where the
frame also has contact shadows (`render.set_contact_shadows`), each pixel takes the darker of the two,
never both. The dimming fades out over the last 30 % of the grass range.

It is off in every preset. Turn it on with the render profile's `terrain_budget.grass_grounding`, or
for one field with `terrain.set_grass { "grounding": true }`; `"auto"` follows the profile again.
Only the `low` tier uses it: `medium` keeps its look, `high` and `ultra` draw real
shadows, and `minimal` stays the cheap fallback. The report's `grounding` says whether the last
frame used it. Off, and on every other tier, the frame is byte-identical to one without the feature.

`terrain.set_grass { "clear": ... }` clears the dimming with the grass. The first frame after the
switch compiles a variant of the terrain shader, so set it at load time, not in play.

To compare: `terrain.set_grass { "quality": "low", "grounding": false }`, `play.step`,
`seeing.screenshot`; then `"grounding": true`, `play.step`, `seeing.screenshot`, and
`seeing.compare_images` on the two.

## Light through the blades: the foliage profile

With the render profile's subsurface switch on (`render.set_subsurface { "enabled": true }`, off in
every preset; ADR-3170) the light the sun sends through a blade is the subsurface foliage profile's
(`book/agents/subsurface.md`) instead of the grass's own back-lit term: the profile's two Gaussians
integrated over a plane as deep as the blade along the sun ray (0.3 mm over `|n · l|`, at most ten
times that), times the class's translucency and its colour. Green gets through furthest; light
grazing a blade gets through less than light crossing it. The report's `subsurface` says whether
the last frame used it. Off, the grass renders byte-identical to a build without it.
`debug_view: 4` shows the transmission itself, raw (not lit, not fogged).

## Trampling

Every foliage pusher tramples the grass (spec 141 § 6.4, § 7.2, ADR-11174): characters, dynamic
and kinematic bodies (`regia_framework`'s `FoliageContactPlugin`, which also adds
`GrassTramplePlugin`), and the synthetic pushers of `foliage.push`. Each simulation tick a pusher
stamps the swept footprint of each of its capsules (the hull of where it was and where it is,
grown by the radius) into a camera-centred trample field: 512² texels of 0.125 m on Desktop High,
256² of 0.25 m on the lower tiers (`config/foliage.ron` tier rows `trample_texels`,
`trample_texel_m`). A body at 30 m/s leaves no gap. Each texel keeps the stamp tick, the strength
and the bend direction; the newest stamp wins.

- **Strength**: `clamp((mass / 70 kg)^(1/3) · (0.5 + 0.5 · min(speed / 2 m/s, 1)), 0, 1)`, times the
  pusher's `FoliageContact::Strength`. A full stamp bends a blade 80° about its root, away from the
  capsule's axis and blended with its velocity, so a walker parts the grass.
- **Recovery**: the blade holds for its class's hold time, then springs back (a damped spring with
  a slight overshoot) over the recovery time. Classes come from `config/foliage.ron`
  `trample_classes`: `lawn` 0.5 s / 1.5 s, `meadow` 2 s / 8 s, `tall_grass` 5 s / 30 s. A grass
  class takes the trample class its name contains, else the one its tallest blade suggests (up to
  0.15 m lawn, up to 0.6 m meadow, taller tall grass).
- **Crushing**: a pusher above 500 kg crushes: 86° and the `crushed` class (30 s / 120 s) whatever
  the grass, so a vehicle's track is still more than half bent a minute later.
- **Trails come back**: the field scrolls in whole texels with the camera. Trails outside it are
  kept as a CPU list of at most 4096 swept segments (oldest dropped; a straight run at a constant
  speed is one segment) and re-stamped when the camera returns. A coarse 1 m grid keeps every
  trail for gameplay (what an AI can see), independent of the camera.
- **Deterministic**: the field is a pure function of the pusher history and the ticks. The CPU
  field is the authority; the GPU applies the same stamps with an atomic max
  (`grass_trample.wgsl`). Motion vectors evaluate the trample at the previous frame's tick.

`foliage.trample { center, radius?, step?, class?, limit? }` samples the texels around a point.
For example, this request returns the field state and samples below:

```json
foliage.trample { "center": [0, 0], "radius": 1, "class": "meadow" }
→ { "tick": 1260, "hz": 60, "epoch": 0, "window": { "origin": [-256, -256], "side": 512, "texel_m": 0.125,
  "bounds": [-32, -32, 32, 32] }, "counts": { "stamps": 1201, "restamps": 0, "trails": 1, "dropped_trails": 0,
  "ticks": 1201, "dropped_pushers": 0, "coarse_cells": 60 }, "classes": [{ "name": "lawn", "hold_s": 0.5,
  "recovery_s": 1.5 }, "..."], "class": "meadow", "coarse_share": 0.87,
  "samples": [{ "x": 0.0, "z": 0.125, "tick": 1201, "age_s": 0.98, "strength": 0.874, "crushed": false,
  "direction": [0.6, 0.8], "bend_deg": 69.9 }] }
```

`radius` 0..=64 m (default 4), `step` at least the texel size (default it), `class` a trample class
name (default `meadow`), `limit` 1..=16384 samples (default 1024). `foliage.clear_trample {}`
clears the texels, the trail list and the coarse grid (`{ cleared, trails_removed }`); the blades
stand up on the next frame. A walk to check by eye: `foliage.push { position: [0, 0.9, -5],
half_height: 0.6, velocity: [0, 0, 1.5], ticks: 400 }`, then `seeing.screenshot` and
`foliage.trample { center: [0, 0], radius: 1 }`.

```json
foliage.clear_trample {}
→ { "cleared": true, "trails_removed": 1 }
```

`terrain.grass` reports `trample` (the blades read the field this frame), `trample_stamps` and
`gust_fronts`.

## Gust fronts across a meadow

With a wind field (`regia_scene::wind_field::WindField`, spec 141 § 5), each blade also responds
to the gust fronts in flight (at most 8) as a single-mode blade (5 Hz for a lawn blade down to 2 Hz
for tall grass, damping 0.3): the closed-form step response to the front's arrival at the blade,
and to its passing one decay length later. Every blade peaks the same time after its own arrival,
so the front is seen sweeping across the meadow at its speed. Without a wind field (or with it
off) the blades sway in the `TerrainWind` exactly as before. The shared world displacement field
(spec 141 § 5.7) reaches grass through `grass::blade_response::displaced_blade` and
`base_excitation_lean` on the CPU; it is zero until that field lands, so nothing moves.

## Errors

| Code | When |
|---|---|
| `F0003` | No `TerrainGrassHandle` resource, or it is not linked to a grass layer (insert `GrassLayer::handle()` or `TerrainSharedDraw::grass_handle()`). |
| `F0003` (`terrain.grass_at`) | No `GrassCoverMap` resource: insert `GrassMask::cover_map(&set, &map)`. |
| `F0002` (`terrain.grass_at`) | `x` or `z` missing or not a finite number, or an unknown parameter. |
| `F0002` | An unknown parameter, a tier name that does not exist, a value of the wrong type (`grounding` takes true, false or `"auto"`), `debug_view` above 4, a `clear` without `at: [x, z]` or with a radius outside (0, 10000] m or a factor outside 0..1. |
| `F0002` (`terrain.load_grass_set`) | `ron` missing or not a string, `dry_run` not a boolean, or an unknown parameter. A bad document is `ok: false` instead (see [Load a grass set](#load-a-grass-set)). |
| `F0003` (`foliage.trample`, `foliage.clear_trample`) | No trample field: add `regia_terrain::grass::trample_run::GrassTramplePlugin` (`FoliageContactPlugin` adds it). |
| `F0002` (`foliage.trample`) | `center` missing or not `[x, z]` / `[x, y, z]`, `radius` outside 0..=64, `step` outside 0.01..=64, `limit` outside 1..=16384, or a `class` that is not a trample class (the message lists them). |

## Host contract

```rust,wrap
# use regia::prelude::*;
# use regia_render::RenderDevice;
# use regia_terrain::{
#     DensityMaps, GrassLayer, GrassMask, GrassMaskInputs, GrassSet, HolesMask, LayerWeightMap,
#     TerrainLayers, TerrainMap, TerrainSharedDraw,
# };
# let app: &mut App = todo!();
# let device: &RenderDevice = todo!();
# let draw: &mut TerrainSharedDraw = todo!();
# let (text, map, layers): (String, TerrainMap, TerrainLayers) = todo!();
# let (weights, maps, holes): (LayerWeightMap, DensityMaps, HolesMask) = todo!();
# let sim_seconds: f32 = 0.0;
let set = GrassSet::from_ron(&text, Some(&layers))?;
let mask = GrassMask::build(&set, &GrassMaskInputs { layers: Some(&layers), painted: Some(&weights),
    density_maps: Some(&maps), holes: Some(&holes), texel_m: 2.0, ..GrassMaskInputs::new(&map) })?;
let layer = GrassLayer::new(&device.device, &device.queue, set, mask)?;
let handle = layer.handle();
draw.set_grass(Some(layer));          // before boxing the terrain draw
app.insert_resource(handle.clone());  // terrain.grass / terrain.set_grass
// every frame (fixed step): the sway clock
handle.set_time(sim_seconds);
```

The tier follows the frame's render profile unless the host or the agent picks one
(`GrassRequest::quality`). `draw.prewarm(format)` builds the pipelines at load time. Grass
grows around the main camera only (a render-to-texture camera sees none). The mask is 2048²
texels at most per class on a 4 km map (2 m texels); `TerrainGrassHandle::scale_density` edits
it at run time (the layer re-uploads it).

## What it costs

`cargo run --release -p regia_terrain --example grass_cost` renders a 4 km tile
(4097² samples) with the winter set at full density, grass off and per tier, and prints the
shared forward, prepass, shadow and frame GPU times (`GRASS_COST_SIZE`, `GRASS_COST_PROFILE`,
`GRASS_COST_TIERS`, `GRASS_COST_EYE`; `GRASS_COST_GROUNDING=1` turns the low tier's grounding on). The measured numbers are in the work report and
`docs/decisions.md` ADR-1400.

## Limits

- Blades sway in the colour, depth and velocity passes. While the sway clock is still, the sun
  cascades get the rest pose, so a retained cascade stays valid. Once the host moves the clock
  (`set_time`), the cascades the dynamic-caster class names draw the swayed blade every frame
  (`vs_grass_shadow_sway`) and report dynamic boxes (spec 88 § 2.4).
- Nothing is drawn into the decal receiver: a scorch decal over grass darkens the blades.
- Clumps root on the base heightfield, sunk a little with distance (up to 0.2 m) where the
  terrain's distant LOD can sit off it.
- Trampled blades bend in the colour, depth, velocity and swayed-shadow passes; the rest-pose
  sun cascades keep the upright blade. `scale_density` stays the tool for burnt ground.
- The blades do not read the camera wind volume yet (two samples per blade, spec 141 § 7.1); they
  read the gust fronts and the `TerrainWind`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
terrain.grass
terrain.grass_at {"x": 12.5, "z": -40.0}
terrain.set_grass {"quality": "high", "shadows": true}
terrain.grass_set
terrain.load_grass_set {"ron": "GrassSet(version: 1, classes: [GrassClass(name: \"reed\", density: 4.0)])", "dry_run": true}
```
