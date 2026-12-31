# Water bodies

Streams, rivers, lakes and the sea, drawn by the runtime frame (ADR-1399). A water body is an
entity with a `regia_terrain::WaterBody`:

- `WaterShape::Plane { center, half_extent, flow }` is a level rectangle (a lake, a pond, the
  sea). The terrain clips it, so make it larger than the water.
- `WaterShape::Outline { level, outline, holes, flow }` (ADR-11579) is a level lake or pond
  bounded by a closed horizontal outline (at least 3 non-self-intersecting `[x, z]` vertices) and
  optional island `holes` strictly inside the outer ring. Its rendered mesh, surface/ray queries
  and buoyancy match the outline and exclude concave bays and islands.
- `WaterShape::Mesh { vertices, indices }` (ADR-14610) is an imported triangle mesh in world
  space: three `indices` per triangle into `vertices`, each a `WaterMeshVertex` with a
  `position`, an optional `flow` `[fx, fz]` and an optional `depth`. Build one with
  `WaterBody::mesh(vertices, indices, transform, look)?` (the `Mat4` moves the positions and turns
  the flow) and move its surface with `body.set_surface_mesh(vertices, indices)?` (a displaced or
  animated surface; the body is unchanged when the new mesh is refused). The surface may slope,
  have holes and come in separate pieces; queries, buoyancy and the draw follow the triangles
  exactly on every tier. Where triangles overlap seen from above, the highest one answers. A ray
  meets the top triangle exactly (ADR-14673): it passes under a sheet that a higher one covers,
  and the step between two pieces at different heights is not a wall. The draw is two-sided, so
  the winding does not matter. Shading starts from the triangle normal. With an attached
  `WaterShore`, the triangle is wet where its height exceeds the baked bed. Outside the field
  the vertex depth still applies. The live sound source follows the longest boundary in 3D,
  falling back to the plan box for a mesh with no open boundary.
- `WaterShape::Ribbon { points }` follows a centerline, source first. Each `RibbonPoint` has the
  surface position (its `y` is the water surface, so the ribbon slopes where the points fall), the
  width bank to bank, the centerline depth and an optional speed. Without a speed the flow comes
  from Manning's equation: the local slope, a rectangular section of `width × depth`, and
  `manning_n` (0.035 by default).

Add `regia_terrain::WaterPlugin`. It draws every body (up to 16, in entity order) from the first
frame after the render device exists, through the frame renderer's translucent layer, so the
water is in `seeing.screenshot`, `render.out` and any host that renders the frame. Nothing here
needs a `Terrain`: the water refracts and reflects whatever the frame drew (terrain, meshes,
scattered stones).

The shoreline plane of a `Terrain` (`terrain.water`, [terrain water](terrain-water.md)) is still
shaded by the offscreen terrain renderer. `WaterPlugin` also keeps it as a runtime body, unless
`water.set { terrain_planes: false }`. The terrain-water-planes paragraph below says how that
body follows the plane.

## What the water does

- **Flow.** The ripples are advected by the surface velocity with two flow-map layers half a
  cycle apart (1.6 s cycle). The velocity follows the ribbon's tangent and drops to zero at the
  banks. Ripples stretch along fast water into streaks, and faster water is choppier.
- **Determinism.** Everything animated is a pure function of the water clock's tick, which
  `WaterPlugin` advances once per `FixedUpdate`. The same tick renders the same bytes on the same
  GPU and driver, at any frame rate. The seconds are reduced in 64-bit before the shader sees them,
  so a 30-day session animates as smoothly as the first minute.
- **Through the water.** The bed shows through by Beer–Lambert absorption along the refracted
  view path plus the light's way down, with in-scatter from suspended matter. On High and Ultra
  the view ray is refracted by Snell's law to the bed (screen-space refraction), and the bed gets
  caustics (thin bright lines from the ripples, faded with depth and distance).
- **Reflection.** On High and Ultra a screen-space ray march finds what the surface reflects.
  When it misses, the frame's own sky in that direction is used where it is on screen, and an
  analytic sky (from the ambient light) otherwise. The sun glint is GGX, with the ripple detail
  that the mip chain averaged away added to the roughness, so distant water glitters instead of
  aliasing. A short screen-space march toward the sun shades glints in bank and rock shadow.
- **Wet banks.** Ground within `wet_height` above the water and `wet_width` beside a ribbon is
  darkened (`wet_darkening`), with a little sky sheen.
- **Standing waves.** Each `WaterObstacle` (a rock at the waterline) bends the flow around it,
  raises pile-up rings upstream and a V-shaped wake downstream at the wavelength of the waves that
  stand still against the flow, `2π v² / g`, clamped to 0.15..=3 m (the value `water.probe` reports
  as `standing_wavelength_m`; a 6 m/s flow is 3 m, not the unclamped 23 m), with whitewater at its
  upstream face. The nearest 32
  (High) or 64 (Ultra) obstacles to the camera are evaluated.
- **Ice.** An optional `IceShelf` freezes the shallowest water and a band along a ribbon's banks,
  with a ragged edge, where the flow is slow.

## Tiers

The tier follows the render preset unless `water.set { tier }` forces one.

| Tier | Presets | What it draws |
|---|---|---|
| `low` | Steam Deck, Mobile Low/High, Desktop Low | Blended over the frame: absorption from the depth buffer, sky and sun reflection, wet banks, ice, one ripple scale. No scene copy, no rays, no obstacles, no caustics. |
| `high` | Desktop High | Composited over a copy of the frame: refraction, 24-step reflection march with 3 refinements, 10-step sun shadow, 32 obstacles, two ripple scales, caustics. |
| `ultra` | Desktop Ultra | High with a 48-step march, 6 refinements, a 16-step sun shadow and 64 obstacles. |

A frame without an HDR target (MSAA, or no post stack) always blends, in display space.

### Low-tier refraction and per-body tiers

Two opt-ins (ADR-14609) let a game spend more on one body without raising the whole tier:

- **One-tap refraction on Low.** `look.low_refraction: true` (with `refraction` above 0) makes a
  Low body read a copy of the frame once, at an offset: the surface normal's share of the Snell
  bend to a flat bed at the pixel's depth, scaled by `refraction`. It is one sample, with no ray
  march and no fix-up of the bed's depth. One depth load masks the offset out where it lands on
  something in front of the surface, so objects in front never refract. The water still blends as
  Low does (absorption, sky reflection, one ripple scale); only the bed seen through it moves. A
  flat surface draws exactly what Low draws without it. Seen from below, the body draws as Low.
  High and Ultra refract regardless of the switch.
- **A body's own tier.** `water.set { body_tier: "high", entity }` (in Rust,
  `WaterBody::tier = Some(WaterTier::High)`) draws that body at High while the others draw at the
  plugin's tier; `auto` (`None`) follows the plugin. The body's path, reflection march, sun shadow,
  obstacle budget, ripple scales, caustics, shore field, swell waves and ocean all follow its own
  tier. Work the frame shares (the scene copy, the ring grid's cells, the ocean maps' size, the
  obstacle list) follows the costliest tier any drawn body uses, reported as
  `last_frame.drawn_tier`. A body pinned to Low in a High frame draws Low.

| Per-tier work | Low | Low + one tap | High | Ultra |
|---|---|---|---|---|
| Scene copy (frame) | no | yes | yes | yes |
| Scene reads per pixel | 0 | 2 color + 1 depth | refraction + 10-tap reflection blur + march | as High |
| Reflection march | 0 | 0 | 24 steps, 3 refinements | 48 steps, 6 refinements |
| Sun shadow march | 0 | 0 | 10 steps | 16 steps |
| Obstacles | 0 | 0 | 32 | 64 |

Budgets per tier on the Steam Deck (RDNA2, 1280x800) are not measured yet: `gpu_timing` and
`frame_gpu_ms` in `water.state` give the water's time on a given device.

Example: on Low, give the first body the one-tap refraction and pin the second to High.

```json
{ "method": "water.set", "params": { "tier": "low", "look": { "low_refraction": true, "refraction": 0.8 } } }
{ "method": "water.set", "params": { "entity": 4294967302, "body_tier": "high" } }
{ "method": "play.step", "params": { "frames": 2 } }
{ "method": "water.state", "params": {} }
```

`last_frame` answers `tier: "low"`, `drawn_tier: "high"`, `pinned_bodies: 1`,
`low_refraction_bodies: 1` and `composite: true` (the scene copy was read); the second body's
`tier` is `"high"` and the first's `look.low_refraction` is `true`.

## Methods

- `water.state` reads everything:
  - `plugin`: whether `WaterSettings` is in the app. When it is absent, `plugin` is `false` and the settings fields (`enabled`, `tier`, `forced_tier`, `debug`, `terrain_planes`, `shore`, `ocean_draw`, `underwater`, `ring_culling`, `ring_snap`, `gpu_timing`) are `null`. `renderer` is a boolean (`false` when the app has no water renderer). `bodies` still lists every `WaterBody` (an empty array when there are none). `clock` is `null` without a `WaterClock`, `sea_wind` is `null` without `SeaWind`, and `last_frame` is `null` when the renderer has not drawn.
  - `enabled`, `tier` (in effect), `forced_tier` (`null`: follows the preset), `debug`.
  - `clock`: `tick`, `step_seconds`, `seconds`, `running`.
  - `renderer`: whether the GPU side exists yet. `last_frame`: what it drew (`bodies`,
    `vertices`, `triangles`, `obstacles` evaluated, `frames_drawn`, `composite` (a scene copy was
    read), `hdr`, `tier`, `drawn_tier` (the costliest tier a body drew at), `pinned_bodies` (bodies
    with their own tier), `low_refraction_bodies` (bodies on Low with the one-tap refraction),
    `tick`, `gpu_ms` (the standalone `gpu_timing` draw) and `frame_gpu_ms` (the frame's own
    water pass, ADR-11579; 0 without frame GPU timing)).
  - `renderer_building`: whether a warm job is building the GPU side now (ADR-11028). In an app
    whose pipeline warm queue runs (any windowed app), `WaterPlugin` builds the water renderer on
    a warm worker, so its pipelines never compile on the frame thread; until it lands `renderer`
    is `false`, nothing is drawn, and methods that need the renderer (`water.ocean_check`, ...)
    answer `F0003` "the water renderer is still being built". Poll `water.state` until
    `renderer_building` is `false` and `renderer` is `true`. Headless apps without warm workers
    build it on the first update, as before.
  - `bodies`: per body, `entity`, `shape` (a plane's `center`, `half_extent` and `flow`; a
    ribbon's `points`, `length_m`, `drop_m`, `width_m` and `speed_m_s` as [min, max]; an outline
    lake's `kind: "outline"`, `level`, `points`, `holes`, `area_m2`, `bounds: [min_x, min_z,
    max_x, max_z]` and `flow`; a mesh's `kind: "mesh"`, `vertices`, `triangles`, `area_m2` (seen
    from above), `bounds: [min_x, min_z, max_x, max_z]`, `height_m: [min_y, max_y]`, `has_flow`
    and `has_depth`),
    `obstacles` (count), `ice`, `manning_n`, `look`, `tier` (the body's own tier, `null`: follows
    the plugin's), `swell` (below; `null` without one) and
    `terrain` (the terrain entity of a shoreline plane's runtime body, else `null`), and
    `shore` (its baked shore field's summary, else `null`; see "Shore").
  - `terrain_planes`: whether each terrain's shoreline plane gets a runtime body; `shore`: whether
    shore fields are used; `wake`: whether floaters' wakes disturb the drawn and queried surface. `wake_field`
    reports the wake field's `patches`, `live` (not yet decayed), `injected` and `dropped` counters
    (`null` without a float wake field).
  - In `last_frame`, the swell's draw: `swell_bodies`, `swell_waves` (drawn, all bodies),
    `swell_waves_dropped` (the 128-wave frame table was full), `ring_cell_m`, `ring_half_cells`,
    `rings`, `ring_vertices`, `ring_triangles` and `ring_origin`; the shore fields bound:
    `shore_fields`, `shore_fields_dropped`, `shore_texels`; the planar reflection (ADR-14835):
    `planar_reflection` (a reflection drawn for this camera was bound and at least one body lies on
    its plane) and `planar_reflection_bodies` (bodies sampling it; see
    [Planar reflections](../systems/planar-reflections.md)).
- `water.probe { at }` takes up to 64 points `[[x, z], ...]`. Each answer names the first body
  (entity order) that holds the point, or `body: null`, and gives `surface_height`, `flow`
  (m/s along x and z), `speed`, `lateral` (meters from a ribbon's centerline, positive to the right
  looking downstream), `half_width` (`null` on a plane), `depth` (the authored centerline depth;
  `null` on a plane), `distance_along`, `froude` (`v / √(g·depth)`) and `standing_wavelength_m`.
- `water.set` takes any of:
  - `enabled` (boolean), `tier` (`auto | low | high | ultra`), `debug` (below);
  - `body_tier` (`auto | low | high | ultra`): one body's own tier (`entity`, or the first body;
    see "Low-tier refraction and per-body tiers");
  - `running` (boolean, holds the clock) and `tick` (sets it);
  - `terrain_planes` (boolean): runtime bodies for the terrains' shoreline planes (default on);
  - `shore` (boolean): use the baked shore fields (default on; see "Shore");
  - `shore_refraction` (boolean, default off) turns waves and lets crests wet sand on a baked
    shore in the draw, surface and ray queries, and buoyancy (ADR-17351).
  - `queries_follow_tier` (boolean, default off): water queries read the surface the tier draws
    instead of the shared CPU mirror (single-player only; see [FFT ocean](water-ocean.md));
  - `wake` (boolean, default on): floaters leave wakes on the drawn and queried surface
    (ADR-15176; see "Floating bodies");
  - `dry_half_life_s` (seconds, default 4.5, 0 turns it off): how fast an object dries after it
    leaves the water (ADR-17430; see "Drying objects");
  - `look` (a patch of the fields below), `ice` (a patch of `width`, `max_depth`, `color`,
    `clarity` over the current or default shelf, or `false` to remove it), `swell` (a patch of
    `waves`, `crest_foam`, `foam_onset` over the current or default swell, or `false` to remove
    it), and `outline` (`{ level?, points: [[x, z], ...], holes?: [[[x, z], ...]], flow?: [fx,
    fz] }` to reshape the body into an outline lake, ADR-11579) or `mesh` (`{ vertices: [[x, y,
    z], ...], indices: [i, ...], flow?: [[fx, fz], ...], depth?: [meters or null, ...] }` in
    world space, one `flow` and `depth` entry per vertex, to reshape the body into a triangle
    mesh, ADR-14610; not together with `outline`) for one body: `entity`, or the first body.
  Everything is validated before anything changes; a refusal changes nothing. Returns `before`
  and `after` (both `water.state`).
- `water.floaters { entity? }` lists the floating bodies (see "Floating bodies").
- `water.wetness { entity? }` reads how wet each object is (see "Drying objects").

| Look field | Meaning | Clear stream |
|---|---|---|
| `absorption` | Beer–Lambert absorption per channel, 1/m | 0.3, 0.1, 0.09 |
| `scattering` | Scattering by suspended matter, 1/m | 0.05 |
| `scatter_color` | Albedo of that matter (linear) | 0.28, 0.3, 0.24 |
| `roughness` | Surface roughness, 0.02..1 | 0.06 |
| `normal_strength` | Ripple slope scale; 0 is a mirror | 1 |
| `ripple_scale` | Ripple tile length, m | 1.5 |
| `refraction` | Screen-space refraction strength, 0..1 | 0.6 |
| `low_refraction` | The one-tap refraction on Low (High and Ultra refract regardless) | false |
| `wet_height`, `wet_width`, `wet_darkening` | Wet band height (m), width beside a ribbon (m), darkening | 0.12, 0.6, 0.45 |
| `foam` | Whitewater at obstacles, 0..4 | 1 |
| `glint` | Sun glint scale | 1 |
| `glitter` | Sun-glitter strength, 0..8. 0 draws none. High and Ultra only (ADR-16468) | 0 |

`WaterLook::lake()` and `WaterLook::ocean()` are the other presets. Their `glitter` is 0.25.
The 0 in the table is the clear-stream value, which is also what a river starts at.
`water.set { look: { glitter } }` patches one body: a patch that omits `glitter` leaves the
body's value, and `glitter: 0` turns it off.

### Lava

`look.lava` (ADR-14606) draws the body as lava: an opaque, self-lit molten surface under a
cellular crust that drifts with the flow (a plane's `flow`, a ribbon's speed). It has no
reflection, refraction, caustics or underwater view, and draws the same way on every tier, Low
included. The melt is hottest in the cracks between crust plates; `ramp` cools it from yellow
toward red as the heat falls, and the plates take the sun and ambient light like rock plus a
faint `crust_glow`. With no light in the scene the cracks still read their emission.

`water.set { look: { lava: { ... } } }` patches the body's lava look (over the default when the
body is water); `lava: false` or `null` turns it back into water. `water.state` reports it as
`bodies[].look.lava` (absent on water).

| Lava field | Meaning | Default |
|---|---|---|
| `emissive` | Melt color at full heat (linear, 0..64 per channel) | 1, 0.36, 0.06 |
| `luminance` | Melt luminance at full heat, cd/m² (0..1 000 000) | 2500 |
| `ramp` | Cooling exponent per channel: radiance × heat^ramp (0.25..16) | 1, 2, 4 |
| `crust_color` | Crust albedo (linear, 0..1) | 0.05, 0.045, 0.04 |
| `crust_coverage` | How closed the crust is, 0..1: 0 wide melt channels (about 2 % crust), 0.5 about a quarter crust, 1 hairline cracks (about four fifths crust) | 0.5 |
| `crust_scale` | Crust plate size, m (0.05..1000) | 2 |
| `crust_glow` | Residual heat of the plates, 0..1 | 0.04 |

```json
{ "method": "water.set", "params": { "look": { "lava": { "luminance": 4000, "crust_coverage": 0.7 } } } }
```

Far away, where the plates are smaller than a pixel, the surface draws the pattern's average
radiance and crust cover instead (worked out on the CPU from the look), so distant lava keeps the
brightness and color of the near surface.

On the composite path (High and Ultra) the crust is shadowed by the sun the same way the water
is: screen-space visibility, and unshadowed when that march is off. Extra directional lights
light the crust. With the sun unshadowed and no extra light, the crust term is the same
sun-plus-ambient product as before. `LavaLook::crust_lit` is the CPU mirror of that term.

`water.surface`, `water.probe`, `water.raycast` and floaters skip a lava body. They answer the
highest non-lava surface, so water under a lava sheet stays wet and a floater does not float on
lava or stir a wake on it. Lava is a separate query, and those queries do not add a wake:
`WaterBody::lava_probe`, `lava_surface_at`, `lava_raycast_all`, `WaterQuery::lava_surface` and
`WaterQuery::lava_raycast`.

`LavaLook::cast_on(heat, offset)` is the irradiance a 1 m² horizontal melt patch sends to a
receiver `offset` meters away (`n` is +Y). A zero, non-finite or downward offset returns zero.
`LavaLook::heat_haze(heat)` is the 0..=1 weight the heat-haze pass reads, and `LavaLook::hooks_at`
packs heat, crust cover, radiance and that weight. The pass itself is
[`render.lava_heat_haze`](lava-haze.md) (ADR-16606): screen-space shimmer above the surface,
off on Low, mobile and Deck, on at strength 1 on desktop High and Ultra.

### Debug views

`water.set { debug }`: `off`, `transmitted` (the bed after absorption plus in-scatter),
`reflected` (what the surface reflects), `normal` (`n · 0.5 + 0.5`), `fresnel`, `masks`
(whitewater in red, ice in green), and three views of the
[shallow-water window](water-shallow.md#what-is-drawn): `depth`, `velocity` and `owner`. Scalar views are scaled to the horizon sky's brightness so
they survive the exposure.

### Errors

- `F0003`: `water.set` without `WaterPlugin`, with an `entity` that has no `WaterBody`, or with
  a `look`, `ice`, `swell`, `ocean` or `sea` edit and no body in the world; `water.floaters` with an `entity` that has no
  `Floater`; `water.wetness` with an `entity` that has no `ObjectWetness`.
- Bad values (an unknown tier, debug view or look field, a look out of range, a negative or
  fractional `tick`) are invalid parameters (`F0002`), as are an empty `water.set`, an `entity`
  without a body edit, a bad `at` point, a zero ray `direction` and a `max_distance` outside
  0..=100 000 m.
- `F0001`: internal; the state could not be serialized. Nothing changes.

## Swell, surface and ray queries

A plane or outline lake can carry a **swell** (ADR-1620). Each trochoidal wave has a
`wavelength` (m, 0.25..2000), a crest-to-trough `height` (m, 0..40), a travel `direction`
`[x, z]`, a `steepness` (0..1: 0 is a sine, 1 the sharpest crest; default 0.5) and a `phase`
(radians, -10 000..10 000, default 0). Each wave runs at its deep-water speed `√(g λ / 2π)` (a 100 m wave: 12.5 m/s, an 8 s
period). A swell also has `crest_foam` (0..4, default 1) and `foam_onset` (0..1, default 0.15):
foam where the surface compresses toward a crest. The sum over the waves of
`steepness · (2π / wavelength) · height / 2` must stay at or below 1, or crests would fold over
themselves; `water.set` refuses more and changes nothing. Ribbons and imported meshes cannot carry swell.

`water.set { swell: { waves: [ { wavelength: 40, height: 1.2, direction: [1, 0.3], steepness: 0.7 },
{ wavelength: 13, height: 0.4, direction: [0.2, 1] } ] } }` puts two waves on the first body.
`water.set { swell: { open_sea: { direction: [1, 0.3], height: 2, wavelength: 45, count: 16 } } }`
makes a deterministic spread instead (`count` a whole number 1..32, default 16; `1.9` is refused, ADR-1769; heights scaled to that
root-sum-square `height`; wavelengths 0.55 to 1.6 times `wavelength`, headings within ±35°, a fold
sum of 0.6 where the waves are steep enough); `crest_foam` and `foam_onset` beside `open_sea`
patch over it. From a host, `Swell::open_sea(direction, height, wavelength, count)` does the same.

The surface is a pure function of the water clock's tick, written once in Rust and mirrored in
the shader, so the same tick renders the same image and answers the same queries:

- `water.surface { at: [[x, z], ...] }` (up to 64 points): per point, the highest wet surface
  over it among every body (ties: the lower entity id, as `water.state` lists them; see "Shore" below), its `height`, unit `normal`, `velocity` (the swell's orbital
  motion plus the plane's drift or a ribbon's flow, m/s), `crest_foam` (0..1, before the look's
  `foam` scale), `rest` (the point on the still plane that moved there) and `miss_m` (what the
  fixed eight-step inverse left; well under a millimeter on a valid swell). It always uses every
  wave, whatever the tier draws. A level plane answers its level, a ribbon its sloped surface.
- `water.raycast { origin, direction, max_distance }` (default 1000 m, at most 100 km): the
  nearest crossing with any body: `hit`, `body`, `distance`, `point`, `normal`, `from_below`
  (the ray started on the underside of the surface; on a steep ribbon that is the side of the slope,
  not whether the origin is lower than the hit), `step_m` (the march step: the ray is clipped to the body's
  box and marched in 128 equal steps, then bisected 24 times, so a crest thinner than one step can
  be missed on a long grazing ray; a mesh body is not marched, its triangles are met exactly and
  `step_m` is 0), `velocity` and `crest_foam`. `hit: false` when there is none.

**Drawing.** A swell plane is drawn on a camera-centered ring grid instead of the 8 × 8 plane
grid: an inner square whose cells span about 6 pixels straight below the camera (a power of two in
meters, so it changes only when the camera height doubles or halves), then rings whose cells
double, out to the far side of the body. A narrower field of view gets more cells per ring, up to
the tier's cap (Low 16, High 32, Ultra 48 across the half square), so a scoped view keeps detail
farther out. Each wave is faded out of the vertex displacement where the grid has fewer than four
vertices per wavelength (and fully gone at two); the shading normal keeps it until it is smaller
than a pixel. The tiers draw at most 8 (Low), 16 (High) or 32 (Ultra) waves per body, the first
ones in the list, so list the largest first. Near the camera the drawn vertices lie on the
surface `water.surface` answers within 1 mm.

**Terrain water planes.** Each terrain's shoreline water plane (`terrain.water`, ADR-1237) is
also drawn in the runtime frame: `WaterPlugin` keeps a plane body over the whole map at the
plane's level, tagged with its terrain (`terrain` in `water.state`). Its look comes from the
plane: extinction from `max_depth`, absorption from `shallow_color`, in-scatter from
`deep_color`, the wet band from `foam_width`, ripples from `wave_amplitude` and
`wave_frequency`. Edit it with `water.set { entity, look | swell }` like any body; a change to
the terrain's plane resets its shape and look and keeps its swell. `water.set { terrain_planes:
false }` removes these bodies.

## Shore

A plane body can carry a **shore field** (spec 87, ADR-1828): per texel over the plane, the water
depth and the signed horizontal distance to the shoreline (positive in the water), baked from the
bed under it. Each terrain's water plane gets one automatically (baked when the plane changes, and
again at most every 32 frames after the terrain is deformed); a host bakes one for its own plane
with `ShoreField::bake_terrain(map, level, min, max, period)` (or `ShoreField::bake` with any bed
function) and inserts `WaterShore { field, period }` on the body's entity. Ribbons never use one.

With a field:

- **Shoaling and breaking.** Each swell wave grows and shortens as linear wave theory says over the
  local depth (its height times the shoaling coefficient, 1 in deep water), and never stands
  taller than 0.78 of the depth; on land it is gone. The drawn swell and `water.surface` use the
  same depth, so near the camera the vertices still lie on the queried surface within 1 mm.
- **Foam.** `breaking` (0..1) rises where a wave nears its breaking height; `shore_foam` (0..1)
  fills the look's `wet_width` band out from the shoreline. High and Ultra draw both into the
  whitewater; Low binds no field (its swell is unshoaled, as it already draws fewer waves).
- **Dry land.** A point whose bed is above the level is not water: `water.surface` answers no body
  there and `water.raycast` passes through, so a hilltop under a terrain's map-wide plane is dry.
- **Answers.** `water.surface` adds `depth_m`, `shore_m` (distance to the shoreline; a ribbon
  reports its bank distance and authored depth), `breaking` and `shore_foam`. `water.raycast`
  adds `depth_m`, `breaking` and `shore_foam` on the hit, and does not include `shore_m`
  (spec 87 § 6).

`water.state` reports each plane's `shore`: `null` or `{ size, cell_m, level, wet_fraction,
max_depth_m, shoreline_texels }`, its `last_frame` the fields bound (`shore_fields`, at most 4 per
frame; `shore_fields_dropped`, `shore_texels`). `water.set { shore: false }` ignores every field
in the frame and the queries (the bakes are kept); `true` uses them again. A field is up to 1024
texels a side (the cell grows on a larger plane, at least 0.25 m). Its bytes (`RGSH`, version 2,
which adds the travel-time field) are a cache: a different version is refused and baked again.

**Refraction and run-up (ADR-16308, ADR-17351).** With `shore` on, enable
`water.set { shore_refraction: true }` to bend swell over a baked bed. Check the switch in
`water.state`. The bake measures travel time `T` back to the shore for the dominant wave
period (8 s by default). Within 200 m of shore, the crest turns toward `−∇T` and its phase
approaches `−ω (t + T) + φ`. Camera movement leaves the phase anchored to the beach. Local
wave speed shortens the orbit and the incidence angle changes the wave height. The stand-in
swell under an FFT ocean uses the same calculation.

A crest approaching a gentle beach can wet the sand for part of a cycle. To check the wet
edge, hold the clock with `water.set { running: false }`. Set `tick` to successive values,
ask `water.surface` at a point just landward of the still waterline, and cast a downward
`water.raycast` through that point. A wet answer has positive `depth_m` and the ray meets
the sheet at the same height. On retreat the answer has `body: null` and the ray misses.
Cliffs suppress run-up. Restore `shore_refraction: false` for shoaling alone. Low draws
without a shore texture. Gameplay keeps the bake by default. With `queries_follow_tier`
on, bodies drawn at Low also skip the bake in surface and ray queries.

## Floating bodies

Give a dynamic rigid body a `Floater` (`regia_terrain::water_body::float`): spheres in the body's
frame (`Floater::sphere(radius)`, or `Floater::box_points(half_extents, [nx, ny, nz])` to fill a
box with spheres of the same total volume). `box_points` may build more than 64 spheres, up to
4096, so the allocation stays bounded; `Floater::validate` rejects any count outside 1..=64,
and each step applies only the first 64. Set `fluid_density` (1000 kg/m³ fresh, 1025 sea),
`linear_drag` (N·s/m against the water's velocity) and `angular_drag`. Add
`regia_framework::buoyancy::BuoyancyPlugin` beside the physics plugin. Every fixed step, before
the physics step, sample the center and four points offset by `radius / √2` along x and z.
A compound hull carries these axes as it pitches and rolls. An isolated sphere
samples horizontally at any orientation.
Each point contributes one fifth of its cap volume. Dry points and failed inverses (a
non-finite `miss` or one greater than half the radius) contribute zero. This gives partial
lift on a bank, a righting moment across a slope, and the original cap for a level hull in still water.
`wet_points` counts spheres, including one with just a wet flank. Drag follows
the swell's orbital velocity, a plane's drift, a stream's flow. The plugin owns the floater's
`ExternalForce` while it is in the water (put a host force on a jointed body instead) and removes
the force it wrote the step the body leaves the water; a body that stays dry keeps whatever force
the host gave it. Same steps, same bits.

`water.floaters { entity? }` lists them in entity order: `points`, `volume_m3`, `fluid_density`,
the drags, `state` (the last step's `force`, `torque`, `submerged_volume_m3`,
`submerged_fraction`, `wet_points` and the water `tick`; `null` before the first step or without
the plugin) and `wake` (the body's injection trail: `last_pos` and `last_tick`; `null` before its
first emission). `F0003` when `entity` has neither a `Floater` nor an `ExactHullFloater`.
Use `water.hull_floaters` to read a multi-hull floater.

### Choosing a buoyancy model

Read `owner` and `problem` on each `water.floaters` or `water.hull_floaters` row,
or at the top level of `physics.aero_shell`. The order below is also the priority
when multiple components are present.

| Owner | Use it for | Component |
|---|---|---|
| `exact_hull` | A convex raft or pontoon whose draft and center of buoyancy matter | `water_body::ExactHullFloater` |
| `sphere` | Spaced samples on long, flexible or irregular shapes in short waves | `water_body::Floater` |
| `hull` | A boat already tuned for multiple closed solids and per-face drag | `water_body::HullFloater` |
| `shell` | A planing boat, seaplane or fin that needs air and water loads, including entry | `AeroShellBody` or the aircraft's shell |

`multiple_buoyancy_models` means two or more choices are enabled. The highest row
wins even when dry. A competing shell keeps its air loads. Remove the unwanted
components to clear the problem. A disabled shell with no floater has a null
owner. The separate `hull.problem` describes geometry.

For a hull, run `water.floater_compare {"entity":4294967297}` after the physics
body has stepped. It uses the exact hull if both hull components are present.
The call leaves the scene alone. It releases two copies with the same mass,
local center of mass and body-aligned moments at rest, 42% immersed on a level
lake. It steps each for 15 seconds at 60 Hz. Compare `hull` and `shell`.

- `waterline_m` is the water height above the body origin, positive below water.
- `pitch_deg` is positive nose up.
- `settle_s` starts the final interval below 0.02 m/s vertical speed and
  0.02 rad/s angular speed. It is null if that interval is under a second.
- `within_bounds` requires both to settle within 3 seconds of each other,
  pitches within 1 degree and waterlines within 1% of the hull's height.

The error codes are `floater_compare_entity` for bad entity bits,
`floater_compare_hull` for missing or invalid hulls, `floater_compare_mass` for a
missing solver body or unusable mass properties, and `floater_compare_trial` for
a solver failure. Parameter validation can also return `F0002`.

To switch in game code, call `regia_framework::buoyancy::HullSource::Exact(&hull)`
or `HullSource::Multi(&hull)`, then `.convert("boat", &mut shapes)` with the
world's `AeroShapes`. Use a new name. Insert the returned shell and density
components together, remove the floaters and keep the collider and mass.
With `AeroShellPlugin` the patches read waves and currents through the same
surface query. To add local swash, publish the wet mesh from
`regia_framework::fluid_water::swash_water_patch(&sim, start, size)` before the
fixed step. Replace the previous window when the input changes and remove it
when dry. Keep the window near the body and record it with replay inputs.

Run `cargo run -p flight_lab -- --water-strip` for a boat, a twin-float seaplane
and a submerged craft with a hinged fin. Use the entity IDs from the scene to
read patch forces with `physics.aero_shell`.

### Exact hulls

For a raft, pontoon or simple boat whose shape determines draft and heel, use
`regia_terrain::water_body::ExactHullFloater`. This is the public alias of
`hull_float::HullFloater`, a closed convex triangle hull of up to 256 vertices in
the body's frame. The part of its volume under the water is computed exactly and
pushes up at its own center. `ExactHullFloater::cuboid(half_extents)` makes a box.
`regia_framework::buoyancy::hull_floater(&shape)` makes one from a box or convex-hull
collider shape and returns `None` for other shapes. `fluid_density`, `linear_drag` and `angular_drag`
mean the same as on a `Floater`; without drag the body bobs and never settles. The same
`BuoyancyPlugin` applies it, with the same force ownership. It leaves one wake, at the body, instead of
one per wet sphere. When a body has both
components the hull is used; remove it to go back to the spheres.

Choose spheres for a long body in short waves or a concave shape: the hull asks for the water once,
over its center, and treats the surface there as a flat plane. A hull whose center is over dry land
gets no force.

`water.floaters` lists these bodies in the same rows. `hull` is `{ vertices, triangles, problem }`
(`null` on a body with spheres alone), and `points` is 0 when there are no spheres. `volume_m3`,
`fluid_density` and the drags are the hull's, and `state.wet_points` counts its vertices under water.
`hull.problem` is `null` for a sound hull. Otherwise it reports what
`ExactHullFloater::validate` found, such as
`hull_floater.open_edges` (the triangles do not close) or `hull_floater.concavity` (a dent, or
triangles wound inward). A hull that encloses no volume (`volume_m3` 0) gets no force.

### Wakes

Each wet sphere leaves a decaying ring and foam at its own position. After the initial
patch, the sphere must travel 0.25 m horizontally to emit again. A turning raft can
therefore leave two trails while its center stays put. Speed relative to the water includes
the body's rotation. The sphere's wet volume divided by the total volume sets its share
of wake amplitude. Hull and sphere forces read the same history at the start of
each fixed step. After sampling, the bridge writes the new rings in entity and
sphere order. A resting floater stops injecting. Rewinding the water tick hides
future patches.

The wake is **authoritative**: `water.surface`, `water.raycast` and the buoyancy the floaters ride
all add the wake's height, foam and a tilted normal. The draw evaluates the same rings
at displaced vertices and uses their slope and foam in shading. Lava ignores wakes. The field is bounded (at
most `MAX_WAKE_PATCHES` = 256 patches, oldest overwritten first; `water.state` reports the
overflow as `wake_field.dropped`). `water.set { wake: false }` turns off wake drawing, queries and
injection (the patches are kept); `true` uses it again. `water.state` answers
`wake` (the switch) and `wake_field` (`patches`, `live`, `injected`, `dropped`). Without a floater
the field is empty, so a scene with none draws exactly as before.

## Hull bodies

A dynamic rigid body can carry a `HullFloater` (`regia_terrain::water_body::HullFloater`) beside
the sphere `Floater`. Each entry of `hulls` is one convex hull in the rigid-body frame, at most
512 hulls, 256 vertices and 512 triangles. Buoyancy is the weight of the water the submerged
part of those hulls displaces. Each wet face also takes a quadratic pressure drag and a skin
drag along the velocity relative to the water, and a tilted surface adds a lift along the slope.
There is no float flag. The body's `mass` against the displaced water decides whether it floats
or sinks. `fluid_density` defaults to fresh water, 1000 kg/m³. A beach scene sets sea water,
1025 kg/m³.

The sample velocity is the water's `flow` at full strength. The log-law bed current, added mass,
slam and air drag are not part of this force. A low-speed surface damper is, so a body can
settle. The relative velocity at a point uses the arm from `center_of_mass`, because
`linear_velocity` is the center-of-mass velocity.

`hull_float_step` is the deterministic step: pure `f32`, `libm` square roots, one fixed order.
It adds the body's weight. `BuoyancyPlugin` writes the same water force as an `ExternalForce`
and does not add weight; the physics step applies weight. A body that also has a `Floater`
keeps the sphere result. The hull system reads the wake and writes none.

`water.hull_floaters` lists every `HullFloater` in entity order: hull count, closed volume,
`fluid_density`, and the last step's force (`null` before the first step). Pass `entity` to ask
for one body. `F0003` when that `entity` has no `HullFloater`.

`water.hull_step` integrates without a world. Give `half` (three positive half-extents of one
box) or `hulls` (each hull has `vertices` and `indices`), not both and not neither. Give `mass`
or `density`. When `mass` is set it wins. When `mass` is absent, the step uses `density` times
the closed hull volume. Optional fields, each with a default: `inv_inertia` (a box without it
uses the solid-box diagonal; `hulls` without it do not spin), `center_of_mass`, `position`
(default `[0, 0.1, 0]`), `rotation` (`[x, y, z, w]`; omitted is the identity),
`linear_velocity`, `angular_velocity`, `fluid_density` (fresh 1000), `water_height` (0),
`water_slope` (`[dh/dx, dh/dz]`, default `[0, 0]`), `flow` (0), `gravity` (9.81 m/s² downward),
`dt` (1/64 s) and `steps` (1). `dt` that is not finite, not positive, or above 1 s is
`hull_water_bad_params`. `steps` above 4096 is `hull_water_steps`. A hull that is empty, not
finite, badly indexed, flat, or over the caps is `hull_water_bad_mesh`. The reply's
`state_hash` is 16 hex digits.

`physics.tincal_import` reads one `document`. The format string is `tincal-physics/1`. A missing
`document`, a value that is not an object, or any other format is `tincal_physics_format`.
`bodies` must be an object (`tincal_physics_body` otherwise). A hull `node` that starts with
`collision_` is a convex proxy. The sidecar does not carry vertices: a host takes them from the
glTF node of the same name. A collision set (collision-set v1) stores geometry only, so this
import does not write one and does not bump that format. `density` alone is the shape density.
A `mass` becomes `mass` divided by the collider volume, the sum of the positive hull `volume`
fields. The body's own `volume` is the render mesh: it is kept and is not used for that density
when hull volumes exist. When `mass` and `density` are both present, `mass` wins. When they
differ by more than 5 percent the reply carries the warning `tincal_mass_density_disagree`.
A `mass` or `density` that is present but not a positive finite number, or a body with neither,
is `tincal_physics_density`. A hull `volume` that is missing or not positive when `mass` is set
is `tincal_physics_volume`. A JSON `null` in either field counts as absent. The density rule is
the one the asset path and the beach lab use ([Beach contracts](beach-contracts.md#density-to-buoyancy)).
Unknown optional fields are accepted. Dynamic `motion` maps to
asleep at spawn.

## Drying objects

A floating body gets wet to the fraction of it that is under water, and keeps that wetness when it
comes out (ADR-17430, spec 99 § 18.6). It loses half of that wetness every `dry_half_life_s` seconds.
The first step below 1/64 sets it to zero. A soaked object reaches 1/64 after six half-lives.
Wet objects draw darker and smoother. When it rains, the larger of the object's wetness and
the rain's wetness counts. `BuoyancyPlugin` keeps the value in
an `ObjectWetness` component on the body, and the body's descendants draw as wet as it is.

`water.wetness` answers `{ dry_half_life_s, count, objects: [{ entity, wet }] }` with `wet` from 0
to 1, in entity order; `entity` asks for one object. To check a dry-off, move a floater out of the
water, step the game by one half-life and read `wet` again: it is half of what it was. The value is
for the picture only. Physics and the network never read it, and each client works it out for
itself.

A kinematic floater gets wet as well, although it takes no force. An object without a `Floater` or
`HullFloater` (a swimming character, for example) has no submerged fraction: write
`ObjectWetness(1.0)` on it when it leaves the water and it dries the same way. A ghosted or x-ray
object shows no wetness. Set `dry_half_life_s` to 0 for objects that are dry as soon as they are
out of the water, and never look wet in it.

## Contact ripples

A hull that crosses the waterline, a body with `Wading`, a body with `WaterSplash`, or
`water.put_ripple` leaves a short-lived ripple sprite (ADR-16548). The sprite is an additive
normal perturbation. It grows and fades, and it carries a spin taken from its position. Sprites
are drawn into a camera-centred slope map that the water shader samples beside the procedural
ripple normal. At most 64 sprites are kept; a new one past that drops the oldest.

The sprite is render-only. It is not added to the wake, and buoyancy does not read it. A hull's
water force is the same whether or not a sprite was recorded. `Wading.feet_drop` is the distance
from the rigid-body origin down to the feet. A `WaterSplash` fires once when the body's origin
crosses downward through the surface; `mass` of 0 uses the rigid body's mass. Going back above
the surface arms another splash.

`water.put_ripple` takes `pos` (`[x, y, z]`, metres), `size` (starting diameter, metres, greater
than 0) and `strength` (slope amplitude, greater than 0). A missing field, a non-number, a
non-finite value, or a size or strength that is not greater than 0 is `water_ripple_bad_params`.
The reply names the field. `water.ripples` returns `count`, `live`, `dropped` and `capacity`.
`count` and `live` are the sprites still drawing. A world with no field answers zeros and the
capacity.

## Water extras

Spec `docs/specs/100-water-extras.md`, ADR-2342. Five additions, **all off by default** (a project
that sets nothing draws what it drew before); each has a switch in `water.set` and a field in
`water.state`.

**Underwater view.** `water.set { underwater: true }`. When the eye is under a body's surface
(the swell included; an ocean plane answers its FFT surface; a ribbon answers its sloped surface),
`last_frame.underwater` is true and `last_frame.underwater_depth_m` says how far under. Overlapping
bodies answer the one whose surface lies highest, as `water.surface` does, and a dry bank (the bed
above the water level, shore switch on) or an outline lake's island hole is not wet. The scene is
fogged by the water column (Beer-Lambert along the ray to the scene or to the surface above, plus
the column's scattered light) and the surface is drawn from below: a window shows the sky or the
scene above, refracted, and beyond the critical angle the surface mirrors the water. Caustics and
sun shafts are an opt-in pass (`water.set_caustics`, [terrain water](terrain-water.md)). Off (the
default) draws nothing from below.

Which side of a surface the eye is on decides whether its top or its underside is drawn. For a ribbon
it is the side of the slope at each pixel (ADR-17421): from beneath a steep ribbon even its lower reach,
below the eye, shows no top, and from in front of its foot the reach above the eye does. Every other
body compares the eye with the surface at that pixel: the plane of the triangle on a mesh body, the level on
a plane or a lake. `water.raycast` from the camera answers the same
side in `from_below` for water; it skips lava. The top-level `underwater` in `water.state` is the switch.

**Ring culling.** `water.set { ring_culling: true }`. The swell ring grid is drawn as index ranges;
the ranges outside the camera's frustum are left out. The picture does not change (over an FFT
ocean too: the boxes take the peaks of the tick's ocean query frame, which culling builds once
per tick when it is on). `last_frame.ring_chunks`,
`ring_chunks_culled` and `ring_triangles_drawn` (against `ring_triangles`) show the saving.

**Per-ring snap.** `water.set { ring_snap: true }`. Each ring of the grid moves in steps of its own
size, so the far rings stop shimmering as the camera moves. `last_frame.ring_origin` is still the
grid's center. A grid with fewer than 8 cells across the half of its inner square does not snap
its rings.

**Sea state from the scene wind.** A plane body with a `WeatherSea { fetch, waves }` component gets
its swell from the sea-state table for the wind in `SeaWind`; on a body with an FFT ocean the
component sets the ocean's `wind_speed` (1 m/s steps, 0.5..40) and `wind_direction` (5 degree
steps) instead and leaves its swell alone. With `regia_framework::sea_weather::SeaWeatherPlugin`
added, `SeaWind` follows the scene's mean surface wind (`SceneWind`, written by the weather or held
by `render.set_foliage_wind`-style manual control); `SceneWindMode::Off` leaves it as the host set
it. `water.set { entity?, sea: { fetch?, waves? } }` adds or patches the component (`fetch`
0.1..1, default 1; `waves` 1..32, default 12), `sea: false` removes it; the body then owns its
swell or ocean wind until the component is removed. `water.state` shows `sea_wind` and, per body,
`sea: { drives, fetch, waves, wind_m_s, force, height_m, wavelength_m }` (`drives` is `swell` or
`ocean_wind`; the Beaufort force, the significant height and the peak wavelength for the current
wind). Errors: `invalid_params` for a fetch or wave count out of range or a ribbon body.

**GPU time.** When frame GPU timing is enabled, `FrameRenderer` draws active water inside its own
`"water"` render pass (inside `translucent_hdr` on HDR frames or `translucent_layers` on display
frames, ADR-11579) and reports its GPU duration in `GpuTimings::water_ms`, `profiler.frame` /
`profiler.capture` (`gpu` row `"water"`), `render.graph`, `play.hitch_report` (`gpu_passes.water_ms`),
telemetry (`gpu_pass_ms.water`), `regia bench` (`gpu_passes_p50_ms.water`), and `water.state`
(`last_frame.frame_gpu_ms`). Every contiguous run of water layers in a frame is timed — including
interleaved water layers separated by non-water translucent layers (ADR-16620) — and their GPU
intervals are summed into `water_ms` while excluding intervening non-water passes. For an isolated
diagnostic draw without frame GPU timing enabled,
`water.set { gpu_timing: N }` still times the water draw on the GPU every N frames (0 stops);
`last_frame.gpu_ms` is that extra draw's timing, `gpu_ms_pixels` the target it covered (the
viewport, each side at most 2048), `gpu_ms_samples` how many ran and `gpu_ms_supported` whether
the device can time passes at all.

**Outline lakes.** Reshape an existing body into a concave lake with an island hole and query it:

```json
{ "method": "water.set", "params": { "outline": { "level": 2.5, "points": [[0, 0], [12, 0], [12, 6], [6, 6], [6, 12], [0, 12]], "holes": [[[1.5, 1.5], [4.5, 1.5], [4.5, 4.5], [1.5, 4.5]]] } } }
{ "method": "water.state", "params": {} }
{ "method": "water.surface", "params": { "at": [[9, 3], [9, 9], [3, 3]] } }
```

`water.state` answers `shape.kind: "outline"`, `points: 6`, `holes: 1`, `area_m2: 99`; `water.surface`
hits the wet arm at `[9, 3]` and returns `body: null` in the concave bay `[9, 9]` and on the island
`[3, 3]`. Invalid outlines (fewer than 3 points, self-intersecting rings, holes touching or leaving
the outer ring) fail with `F0002` and leave the body unchanged.

Give this lake waves with `water.set { swell: { open_sea: { height: 0.4, wavelength: 8, count: 4 } } }`.
Use `water.set_mode { mode: "fft" }` for a spectral lake and `mode: "swell"` to switch back.
The lake moves vertically. The island and concave bay stay dry in both modes. Queries
return the requested horizontal coordinates as `rest`. The mesh subdivides shared edges
toward 2 m, up to 8192 vertices. The rectangular ocean grid is reserved for planes.

**Mesh bodies.** Reshape a body into an L of six triangles at `y = 1.5` (the square with `x` and
`z` both in `0..6` is the gap) and query it:

```json
{ "method": "water.set", "params": { "mesh": { "vertices": [[-6, 1.5, -6], [0, 1.5, -6], [6, 1.5, -6], [6, 1.5, 0], [0, 1.5, 0], [-6, 1.5, 0], [0, 1.5, 6], [-6, 1.5, 6]], "indices": [0, 1, 4, 0, 4, 5, 1, 2, 3, 1, 3, 4, 5, 4, 6, 5, 6, 7] } } }
{ "method": "water.state", "params": {} }
{ "method": "water.surface", "params": { "at": [[-3, 3], [3, -3], [-3, -3], [3, 3]] } }
```

`water.state` answers `shape.kind: "mesh"`, `vertices: 8`, `triangles: 6`, `area_m2: 108`;
`water.surface` hits all three arms at height 1.5 and returns `body: null` in the gap `[3, 3]`.
Out-of-range indices, a count of indices that is not a multiple of 3, non-finite positions, flow
faster than the water limit, depths outside 0..1000 m, more than 65536 vertices or triangles, a
mesh with no triangle that has area seen from above, or a swell, ocean or sea on the body fail
with `F0002` and leave the body unchanged.

Example: with the camera under a sea, turn the extras on, let a few frames run, read the state
and a screenshot, then switch everything back off.

```json
{ "method": "water.set", "params": { "underwater": true, "ring_culling": true, "gpu_timing": 30 } }
{ "method": "play.step", "params": { "frames": 60 } }
{ "method": "water.state", "params": {} }
{ "method": "seeing.screenshot", "params": {} }
{ "method": "water.set", "params": { "underwater": false, "ring_culling": false, "gpu_timing": 0 } }
```

With the eye 1.3 m under a plane at y = 3, `water.state` answers `last_frame.underwater: true`,
`underwater_depth_m` near 1.3 and `ring_chunks_culled` above 0 when part of the grid is behind
the eye; on a card with timestamps `gpu_ms` is above 0 after 30 frames (on lavapipe
`gpu_ms_supported` is false and `gpu_ms` stays 0). A sea that follows the wind:

```json
{ "method": "water.set", "params": { "sea": { "fetch": 1.0, "waves": 12 } } }
{ "method": "water.state", "params": {} }
```

With `SeaWeatherPlugin` added and a 20 m/s scene wind, the body's `sea` reads `force: 8` and
`height_m` near 8.5 (`drives: "ocean_wind"` on a body with an FFT ocean, whose `ocean.wind_speed`
becomes 20).

### Extra directional lights and their shadows (ADR-10495)

`FrameRenderer` forwards the frame's active extra directional lights (up to 3 besides the sun,
ADR-7211, ADR-15783) with its shadow tile list and shadow atlas through `TranslucentLayer::bind_light_shadows`
automatically. The water adds each light's glint, the light it sends into the water (in-scatter,
foam, and the underwater column), its bed and underwater caustics (when caustics are enabled), and
its volumetric light shafts (underwater and `shafts_from_above`), looking each light up in its own
shadow cascades (ADR-10214): a 3 × 3 compare in the light's tile for surface, bed, and above-water
shaft occluders, plus the submerged-caster test in the shaft march, faded to lit over the last
tenth of the last cascade. A light the frame does not shadow (its tier's cap, `cast_shadows` off)
is shaded unshadowed. Without extra lights bound, the extra caustic tiles and extra shaft loops do
no work and the water draws byte-identical output. A device whose fragment stage has no storage
buffers (WebGL2) shades the extra lights unshadowed.

### Surface fog, aerial perspective and submerged particles (ADR-15783)

- **Height fog and aerial perspective.** `FrameRenderer` binds the frame's active fog (`LayerFog`:
  exponential height fog, linear distance fog, analytic aerial perspective, and the outdoor
  physical-atmosphere aerial LUT and froxel fog when those passes ran) to translucent layers. The
  water shader applies the same composed `(L, T)` fog to its own surface reflection, sun and
  extra-light glints, in-scatter, foam, ice, and lava at the surface depth without double-fogging
  the already-fogged refracted bed. When fog is disabled, the path is skipped completely.
- **Submerged VFX particles.** When an active VFX layer (`regia_vfx`) requests the water surface
  (`TranslucentLayer::wants_water_surface`), the water layer publishes a cached viewport-sized
  surface depth and column-optics buffer (`LayerWaterSurface`: hardware surface depth, `sigma_t`,
  surface transmittance, and underwater volume radiance). Billboards, mesh particles, and trail
  ribbons depth-test against that surface: particles above the water stay unchanged; particles
  below the water surface (seen from above) are attenuated by surface transmittance and
  Beer–Lambert extinction along the submerged path (blocked by opaque lava, thick ice, or total
  internal reflection outside Snell's window); underwater particles seen from below take water
  extinction and column in-scatter matching the underwater fog. When no particle layer requests it
  (including idle VFX frames), the surface pass does not run.

`water.state` → `last_frame` reports `extra_lights` (the slots the frame bound that are on) and
`extra_light_shadows` (of them, those with a shadow tile the water reads). No new method, setting
or error code.

```json
{ "method": "water.state", "params": {} }
```

With a second directional light (`cast_shadows: true`) on Desktop High and the water on screen,
`last_frame` answers `extra_lights: 1` and `extra_light_shadows: 1` once the frame binds them; with
the light's `cast_shadows` off, `extra_light_shadows: 0`.

## Recipes

**Float a crate and check it.** Spawn a dynamic box with `Floater::box_points([0.5, 0.5, 0.5],
[4, 4, 4])` and a mass of 500 kg over a lake, run a few seconds, then `water.floaters`:
`submerged_fraction` settles near 0.5 (half the water's density) and `force` near the weight.

**Float a raft at its exact draft.** Spawn a dynamic box of half extents `[0.5, 0.25, 0.5]` and
300 kg with `HullFloater::cuboid([0.5, 0.25, 0.5])`, `linear_drag` 5000 and `angular_drag` 2000 over
a lake, run 20 s, then `water.floaters`: `hull.problem` is `null`, `submerged_volume_m3` is 0.3 (the
mass over the water's density) and the box's underside is 0.3 m below the surface.

**Check a coast.** With a terrain water plane, `water.state` shows its `shore`; `water.surface`
along a line from the sea up the beach gives `depth_m` falling to 0, `shore_m` falling to 0,
`breaking` rising where the swell nears its breaking height, then no body on the sand.

**Put a sea under a coast and check it.** `water.set { entity, swell: { waves: [...] } }`, then
`water.set { running: false, tick: 600 }`; `water.surface { at }` along the shore gives the
heights; `seeing.screenshot` twice at tick 600 hashes the same; `water.raycast` from the camera
toward a buoy point finds where the eye ray meets the water.

**Check the stream reads as moving.** `water.set { running: false, tick: 600 }`, take
`seeing.screenshot`, then `water.set { tick: 615 }` and take another. The water pixels differ, the
banks do not. Two screenshots at the same tick have the same hash.

**Find why water looks wrong.** Switch `debug` through `transmitted`, `reflected` and `fresnel`.
A milky surface with a clear `transmitted` view is the reflection (or the sky it falls back to);
a green or murky `transmitted` view is the absorption and scattering.

**Place standing waves.** Probe the rock's position with `water.probe`: `standing_wavelength_m`
is the crest spacing the obstacle will raise, and `froude` above 1 marks fast, shallow water.

## Known limits

- Lava is drawn from both sides and writes scene depth after the colour pass (single-sample
  `Depth32Float`). The colour pass stays read-only. Screen-space reflections run before that
  depth write, so they miss lava in the same frame. `LavaLook::heat_haze` is the melt weight;
  the shimmer strength is [`render.lava_heat_haze`](lava-haze.md).

- Underwater: caustics and shafts are off unless `water.set_caustics` turns them on. The fog ends at
  a plane's or an outline lake's rectangle; a ribbon is fogged through the surface height at the
  eye treated as a local level (a stream's banks do not clip the fog).
- Screen-space reflection and refraction only know what is on screen; off-screen reflections fall
  back to the sky, unless the body lies on a `PlanarReflector`'s plane that drew a view this frame.
- A sharp bend in a ribbon can overlap the inner bank's triangles; keep the point spacing well
  under the radius of the bend.
- Refraction uses one dominant-period travel-time field. The run-up envelope estimates a
  moving wet edge. Use the swash strip when a local shallow-water simulation is needed.
- A sparse mesh may undersample a short wave or a wake. A lake preserves its authored
  outline even where a horizontal orbit would carry water beyond it.
- A mesh sound source follows one primary boundary. Contact ripple sprites are separate
  from the wake field and have no effect on buoyancy.
- Extra directional lights (ADR-10495, ADR-15783) light the surface, the water below it, the underwater
  column's in-scatter, caustics and volumetric shafts through their shadow cascades (up to 3 extra
  directional lights). Their surface glint is cut by their shadow cascades rather than by the
  screen-space sun march, and devices without fragment storage buffers (WebGL2) shade extra lights
  unshadowed.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
water.floaters
water.hull_floaters
water.wetness
water.floater_compare {"entity":4294967297}
physics.aero_shell {"entity":4294967297,"limit":8}
water.hull_step {"half":[0.5,0.25,0.2],"density":500,"steps":1,"dt":0.015625,"fluid_density":1025}
physics.tincal_import {"document":{"format":"tincal-physics/1","bodies":{"shell":{"density":450.0,"hulls":[{"node":"collision_shell","volume":0.001}]}}}}
water.probe {"at": [[12.0, -3.5]]}
water.raycast {"direction": [0.0, -0.4, 1.0], "max_distance": 500.0, "origin": [0.0, 30.0, -40.0]}
water.surface {"at": [[12.0, -3.5], [40.0, 8.0]]}
water.put_ripple {"pos":[1.0,0.0,2.0],"size":0.8,"strength":0.4}
water.ripples
```
