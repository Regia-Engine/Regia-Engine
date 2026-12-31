# Broken clouds in the path tracer and the cloud light switches

ADR-3252 extends the path-traced cloud field ([Path-traced cloud layer](pt-cloud-layer.md)) to broken clouds with a known
answer, measures the raster's ground light under broken clouds against the tracer, and adds two default-off renderer
switches for the raster. The switches change the look, so both are off by default: compare the plates before turning
one on.

## A broken field with a closed form

`PtCloudDensity::Waves { peak, period_m }` fills the layer with bands along world Z: the normalised density is
`peak · ½ (1 + cos(2π x / period_m))` from the base to the top. A ray's optical depth through it has a closed form,
`regia_pt::cloud::wave_optical_depth(field, origin, dir)`, so the tracer's delta tracking (free flights) and ratio
tracking (shadow rays) are checked against `exp(−τ)` pixel by pixel, not only on a uniform layer.

`regia_pt::cloud::cpu_wave_tracking(field, origin, dir, walks, seed)` runs the same two estimators on the CPU
(deterministic per seed): both converge to the closed form. The raster sky's own density (`PtCloudDensity::Noise`) has one
definition, `regia::cloud_density`, which both the raster and the tracer import, so there is no CPU copy of it to keep
equal.

## The broken-cloud plates

```text
cargo run --release -p regia_pt --example cloud_compare -- --broken \
    [--width 48] [--spp 32] [--bounces 256] [--plates DIR] [--rows-rs FILE] [--deck] [--fog] [--no-views]
```

Cases: the default layer at 25 %, 50 % and 80 % coverage, sun 60° and 15° (behind the camera). Lines:

- `"kind": "broken_ground"`: a camera looking down at the ground from 800 m over a 12 km footprint. `pt_total` is the
  traced ground light (sun and sky, every order) over the clear ground; `uniform_mix_total` is the old estimate (a
  uniform slab of the column's depth, mixed with clear by coverage). `plates` has one entry per raster model and switch
  set: `model` is `screen` (the default frame: the screen-space cloud shadow multiplies the whole lit pixel) or
  `map_sky` (`shadow_map` and `overcast_ibl` on: the transmittance map darkens the sun term and the overcast factor
  dims the sky light); `switches` is `off`, `delta`, `two_stream` or `both`; `raster_total`, `luminance_log2`
  (`log2(raster / traced)`, stops, negative where the raster is darker), `flip_mean` and `flip_p95` (LDR FLIP at one
  exposure, the clear ground at mid grey).
- `"kind": "broken_view"`: the sky view (Desktop High march composited over the clear sky) against the trace:
  `luminance_ratio`, `flip_mean`, `flip_p95` and the `measure` block of the standard views. The switches do not touch the
  view march.
- `--deck`: `"kind": "deck_bounce"` for decks of depth 2, 4 and 8: the ground's irradiance over albedo 0.8 against 0.2,
  traced and from the 1D transport reference, for the sun and for a uniform sky. Over open ground with no air the two are
  equal; under a deck the ground's reflected light comes back off the cloud base. The shipped raster's gain is 1.
- `--fog`: `"kind": "fog_under_clouds"`: fog (0 to 300 m) under bands of peak depth 3 or 8, sun 60° or 30°: the traced fog
  radiance in a band's shadow over that in a gap, single scattering (`pt_single_ratio`, which equals the closed-form
  beam ratio `analytic_ratio`) and every order (`pt_all_ratio`), against the raster's fog coupling (`raster_ratio`, the
  transmittance map's march) and with the delta-scaled switch (`raster_delta_ratio`).

`--plates DIR` writes `<case>_ground_pt.png`, `<case>_ground_<model>_<switches>.png` and `..._flip.png`, and
`<case>_view_pt.png`, `_view_raster.png`, `_view_flip.png`. `--rows-rs FILE` writes the ground rows as the table
`render.get_clouds` reports (`crates/regia_agent_render/src/clouds_pt_rows.rs`).

The example needs a GPU adapter (lavapipe is enough at the default sizes, slowly).

## The switches

| `CloudSettings` field | Default | What it does |
|---|---|---|
| `delta_scaled_shadow` | off | The cloud transmittance map (`fs_cloud_shadow_map`) and the screen-space shadow (`fs_cloud_shadow`) keep `CLOUD_DELTA_SHADOW_SCALE` = `1 − g²` = 0.2775 of the column's optical depth (delta-Eddington scaling, droplet `g` = 0.85): light a droplet scatters forward along the sun stays in the beam. The fog coupling reads the same map. |
| `two_stream_sky` | off | The overcast factor of the sky light (ADR-321) comes from `cloud_two_stream_sky_keep`: the mean over the weather map's columns of the two-stream diffuse transmittance `1 / (1 + ¾ (1 − g) τ)` of each column, with the ground's light the cloud base sends back, `T / (1 − a (1 − T))`. Needs `overcast_ibl`. |

Off, every frame is the frame it was, bit for bit (the passes keep the old expressions on the off branch). On, only
cloud-shadowed pixels and cloudy skies change (`crates/regia_render/tests/cloud_light_switches.rs`).

## From an agent

`render.get_clouds` reports `delta_scaled_shadow`, `two_stream_sky` and a `pt_compare` block:

- `delta_shadow_depth_scale`: 0.2775.
- `sky_keep`: `{ adr321, two_stream }`, the sky light the current layer keeps under each model (1 without clouds).
- `source` and `broken_cloud_rows`: the recorded rows of `cloud_compare --broken` (layer, coverage, sun elevation,
  model, switches, `raster_total`, `pt_total`, `uniform_mix_total`, `luminance_log2`, `flip_mean`).

`render.set_clouds { "delta_scaled_shadow": true, "two_stream_sky": true }` turns them on (with `shadow_map` and
`overcast_ibl` for the `map_sky` model). A non-boolean value answers error `F0002` (invalid parameters) naming the field and changes nothing.

```json
{"method": "render.set_clouds", "params": {"coverage": 0.5, "overcast_ibl": true, "two_stream_sky": true}}
{"method": "render.get_clouds"}
```

Judge the look with `render.screenshot` before and after; the rows say which way each switch moves the ground light.
