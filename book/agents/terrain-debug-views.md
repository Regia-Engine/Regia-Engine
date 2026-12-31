# Terrain debug views

Use these views to find out why terrain looks too dark or too bright: which term is wrong (albedo, sun visibility, the
sun's angle, the sky light, occlusion), measured on the frame the game actually renders. The shared terrain pass
(`TerrainSharedDraw`) has 17 views. Two agent methods switch them on a running frame. The host inserts
`regia_terrain::TerrainDebugViewControl(draw.debug_view_handle())` with its terrain draw (the showcase host does). The
draw reads the view at its next prepare. Without that resource both methods answer `F0003`. An unknown view is `F0002`.

## `terrain.get_debug_view`

`{}` → `{ view: { id, name, channels }, views: [{ id, name, channels }] }`. `view` is the one in effect (`0` / `off` is
the lit terrain). A number the table does not name has `name: null`.

## `terrain.set_debug_view`

`{ "view": 8 }` or `{ "view": "sun_split" }` → `{ before, after }`. Names are case-insensitive. `off` restores the
lit terrain.

| id | name | channels |
|---|---|---|
| 0 | `off` | the lit terrain |
| 1 | `lod` | the lit terrain tinted by CDLOD level |
| 2 | `n_dot_l` | grey: N·L of the shading normal |
| 3 | `albedo` | rgb: the blended albedo before lighting |
| 4 | `layer_weights` | rgb: weights of the first three layers |
| 5 | `slope` | grey: slope, 90° = 1 |
| 6 | `height` | grey: normalised height |
| 7 | `sim_agreement` | green/blue agree with the physics heightfield, red/yellow do not |
| 8 | `sun_split` | R cascade shadow, G heightfield shadow × micro shadow, B N·L, each × the views' scale. R×G is the lit visibility only when one shadow is 0 or 1 |
| 9 | `indirect_split` | unscaled. Per unit albedo, irradiance / π: R sky and ground ambient, G planet-shine, B terrain bounce before probes replace it |
| 10 | `near_field` | R near-field strength, G icy (crust), B frost |
| 11 | `cascade_shadow` | grey: the cascade shadow alone |
| 12 | `cascade_occluder` | R metres the cascade depth sits in front (÷ 2), G cascade index ÷ 3, B metres behind (÷ 2) |
| 13 | `far_sun` | R heightfield sun visibility to ~2 km, G distance of the first occluder ÷ 2 km |
| 14 | `occlusion_relief` | R heightfield cavity, G baked macro AO, B irradiance-probe coverage |
| 15 | `occlusion_texture` | R layers' ORM occlusion, G screen-space AO, B 1 |
| 16 | `normal` | rgb: shading normal as 0.5 + 0.5·n |

## Cost views

These views time the terrain's forward cost. They draw the wrong picture on purpose. Each one switches one term of the shared colour
pass off. Run `play.hitch_report` with each view and compare `gpu_passes.forward_split.shared_ms` with the baseline, view 70.
The difference is what that term costs. Views 70–95 run the full shader, as the lit terrain does when a ground look is on
(ADR-1491). Compare them with view 70, not with view 0, because the shipped shader compiles these switches out. They keep the terrain
virtual texture's surface where it hits. `terrain.set_debug_view` accepts them by number or name. `terrain.get_debug_view`
lists only the views above, and it shows a selected cost view by its id and name.

| id | name | switched off |
|---|---|---|
| 70 | `cost_baseline` | nothing (the full shader) |
| 71 | `cost_probes` | the irradiance probes (`engine_gi`) |
| 72 | `cost_sky_map` | the sky irradiance map's directional sky and ground ambient |
| 73 | `cost_mesh_occluders` | the mesh occluder boxes' ambient |
| 74 | `cost_contact` | the rock contact occlusion |
| 75 | `cost_sun_specular` | the sun's GGX lobe and glints |
| 76 | `cost_sky_reflection` | the sky reflection |
| 77 | `cost_local_lights` | point, spot and extra directional lights |
| 78 | `cost_vt_cached` | every surface term the virtual texture's split mode caches (83, 86, 87, 88) |
| 79–89 | `cost_footprint_normal`, `cost_layers`, `cost_mid_detail`, `cost_strata`, `cost_cliff_relief`, `cost_rock`, `cost_talus`, `cost_relief_march`, `cost_cavity`, `cost_horizon`, `cost_macro` | one surface term each |
| 90 | `cost_stochastic` | stochastic anti-tiling (one tap per layer) |
| 91 | `cost_height_blend` | the height blend |
| 92 | `cost_tiling_ab` | both 90 and 91 |
| 93 | `cost_cascade_shadow` | the cascade sun shadow (sun visibility 1) |
| 94 | `cost_ground_sun` | the cascade taps for the sunlit ground in front of a sloped face |
| 95 | `cost_fill` | the planet-shine fill |
| 98 | `cost_surface_probe` | the layers. A flat grey surface instead, with the virtual texture bypassed. The shipped shader keeps this switch, so compare it with view 0 |

Example: `{ "view": "cost_cascade_shadow" }`, then `play.hitch_report { "seconds": 4 }`. Repeat for `cost_baseline` and take
the difference of the medians.

## Reading the numbers

On the HDR target, a value of 1 prints like a white Lambert surface in full sun (`E_sun / π`, the scale `dbg_k`). The
views are written with the HDR target's pre-exposure, as the lit terrain is, so the frame's exposure applies to them
as it does to the lit frame: at a sunlit exposure (EV100 14.5) a weight of 1 prints near white, not clipped (ADR-14970).
Read values from a float dump, not the PNG:
`seeing.dump_resource { "label": "exposed", "format": "exr" }` after each view. Within one view, compare channels
directly. Across views, divide by `dbg_k`, which is the B channel of view 15 (always 1 · `dbg_k`):

- albedo = view 3 / `dbg_k`; N·L = view 8 B / `dbg_k`.
- View 8 R is the cascade shadow and view 8 G is the heightfield self-shadow times the micro shadow, each
  times `dbg_k`. The lit sun visibility is `min(cascade, heightfield) × micro`. That equals view 8 R × G /
  `dbg_k²` when one of those two shadows is 0 or 1. When both sit between 0 and 1, the product is smaller
  than the lit visibility.
- View 9 is stored without `dbg_k`. R is sky and ground ambient after occlusion, G is planet-shine fill, and
  B is the terrain-bounce estimate before irradiance probes replace it. The lit frame multiplies that bounce
  by `1 − probe coverage` (view 14 B). Where view 14 B is 1, skip view 9 B.
- Where the two sun shadows are not both partial and probe coverage is 0, lit radiance is about
  albedo × (`dbg_k` · R·G·B of view 8 / `dbg_k³` + view 9 R + view 9 B). That
  comparison is not a ±5 % match on ground where both shadows are partial, or where probes cover the point.

To compare with the sky, normalise each frame by the median of its own sky pixels; that cancels each frame's auto
exposure. Pin the exposure (`render.set_exposure_settings { auto_exposure: false, exposure_ev }`) for absolute values:
`exposed / exposure_from_ev100(ev)` is cd/m².

## Worked example

Look round 2 found the showcase ground about 4× darker than the sky (ADR-1447). On open ground in shot 1 the views gave:
albedo 0.196, cascade shadow 1, N·L 0.35 (sin 20.5°), cavity, macro AO, ORM AO and SSAO all 0.99–1.0, probe coverage 1,
and sky light 0.20 of the sun. Every terrain term was as designed. The cause was upstream: the atmosphere's sun was
0.81× its own sky table value (fixed in ADR-1447), plus a bright horizon band in the sky model.

### A straight grass-to-rock line on a hillside

A hillside that switches from grass to rock along one sharp, straight line, instead of a gradient, is usually a coverage
gap in the layer rules, not a blend fault (ADR-14903). To find it:

1. Place the camera on the line (`camera.set_path` with one held key and a `look_at` point) and capture
   `layer_weights` (view 4), `slope` (view 5) and `albedo` (view 3) with `seeing.screenshot`.
2. In `layer_weights`, a blend shows as a red-to-green gradient across a band of slopes. A gap shows as pure red
   (layer 0) meeting pure green (layer 1) along a line of constant grey in the `slope` view.
3. Check the rules: where no layer's slope and altitude bands cover the ground, the terrain gives layer 0 full weight.
   Where the next layer's band starts, that layer takes all the weight, so the frame shows a line. In the showcase
   scene, grass stopped at 70 m and snow started at 85 m, so steep ground between them flipped from grass to rock
   at rock's 0.35 rad slope start.
4. Fix the rules so the bands overlap, for example by letting grass reach the snow line. Height blend is not the cause.
   It narrows a slope transition, so a high `height_blend` on both layers can make a wide ramp look like a line from a
   distance. It leaves a layer without a step only while `hb_a/2 + hb_b/2 < 1 − mix(0.5, 0.12, max hb)` for every
   pair of layers that meet.

Altitude bands draw a contour line of their own. The ramp at each band edge is `clamp(blend_sharpness / span, 0.01,
0.5)` of the band's span, so `blend_sharpness` acts as a width in metres and an 80–115 m band ramps over about 1 m.
`samples/showcase/tests/example_slope.rs` captures these views on the showcase hillside at six distances and counts
hard grass steps. `samples/showcase/tests/layer_blend.rs` checks the plain, triplanar and height-blended slope
blends on a synthetic hillside.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
terrain.get_debug_view
terrain.set_debug_view {"view": "sun_split"}
```
