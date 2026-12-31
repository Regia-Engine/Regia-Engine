# BRDF energy model

A surface should never reflect more light than it receives. The shipped BRDF breaks that rule
at grazing angles. A white dielectric seen nearly edge-on reflects 1.68 times the incident
energy without the material's `multi_scatter` flag. With the flag it reached 1.12 times until the
DFG table integrated the same lobe as the direct light (ADR-16237); it now stays within 1.004. The
look-measure audit found the excess, and `regia_pt`'s `cpu_brdf.rs` tests pin those bounds. Without
`multi_scatter`, the rims of light-coloured plastic, paint and stone come out too bright, most in
an even, bright environment.

ADR-2632 adds an energy-conserving model next to the shipped one:

| Model | What it does |
|---|---|
| `legacy` (default) | The shipped BRDF. The diffuse is Lambert × (1 − F(l·h)). With `multi_scatter`, the GGX lobe takes Turquin's scale and the diffuse takes 1 − the single-scatter albedo. Every shipped frame and golden image uses it. |
| `compensated` | Kulla & Conty 2017. The multiple-scattering lobe is added as a reciprocal term. The diffuse is coupled to the whole specular layer at both the view and the light cosine. The image-light diffuse takes the share the split-sum specular and its multiple scattering leave, but only where the shader adds that reflection. |

Under `compensated`, a white furnace returns at most 1 + 0.01 at every view angle (n·v 0.05 to
0.95), roughness (0.05 to 1) and metallic value, with and without `multi_scatter`. The 0.01 is
the 32 × 32 DFG table's bilinear lookup. The model is reciprocal: f(v, l) = f(l, v). White materials with
`multi_scatter` stay at 0.95 or more, so the excess is not traded for a deficit. The CPU sweep and
the path tracer's furnace on lavapipe check all of this. See `docs/evidence/brdf-energy/` for the
before and after plates.

The new model changes every lit pixel, so it is opt-in. Nothing changes until you choose
`compensated`.

## Where it applies

- **Forward shader.** `lab_forward.wgsl` with the define `BRDF_ENERGY_COMPENSATED` covers the
  sun, the local lights (the diffuse coupling sits at the light's centre for sphere lights) and
  the image-light, probe and lightmap diffuse. Area emitters (LTC) and the glass front layer keep
  the legacy form.
- **Visibility buffer.** The resolve is built from the forward shader and takes the same define.
- **Where the diffuse gives way.** The image-light diffuse gives up only what a reflection
  returns beside it. A flat ambient (no image light), an interior's neutral floor, and the share
  of the light no probe reflection covers keep the whole diffuse, as in `legacy`. Without that
  rule, a white sphere under a flat ambient lost the whole Fresnel share at its rim and nothing
  came back as a reflection. The raster furnace test checks that these frames match `legacy`.
- **Lite (Mobile) shader.** `forward_mobile.wgsl` has a cheap form. Image-light diffuse that has
  a reflection beside it is multiplied by 1 − (F0·scale + bias) from the analytic split-sum fit
  at the view cosine. A direct light evaluates that fit at the view cosine and at the light
  cosine and keeps the minimum of the two leaves. The minimum equals the view leave when the
  cosines match, so a head-on fragment stays one partition. The floor, the flat ambient and an
  interior lightmap keep the whole diffuse. There is no table fetch.
- **Path tracer.** `PtScene::brdf_energy` sets it (`PtScene::new` takes the process-wide model), and the
  kernel reads it from `globals.dfg.z`.
  The tracer runs the same `pbr_brdf.wgsl::with_compensation` as the forward pass.
- **CPU mirror.** `regia_render::brdf_energy::compensated_terms` and
  `regia_pt::cpu_brdf::brdf_cos_energy` / `directional_albedo_energy` mirror the shader math.

## Methods

- `render.brdf_energy` reads the current state:
  - `mode`: the process-wide model that forward modules compose with.
  - `env`: the value of `REGIA_BRDF_ENERGY`.
  - `profile`: the render profile's `brdf_energy` field.
  - `preset`: the preset the profile still matches. Opting in does not make the profile custom.
  - `applies_to`: what a change reaches.

  `profile` and `preset` are `null` when the app has no `RenderSettings`.
- `render.set_brdf_energy {"mode": "compensated"}` sets the process-wide model and the profile
  field, then answers with the new state.

```json
{"method": "render.set_brdf_energy", "params": {"mode": "compensated"}}
{"method": "render.brdf_energy", "params": {}}
```

`render_into` latches the process model when it opens the frame recording context, and `prewarm`
latches at its start. An open frame keeps the model
it began with. A second begin while the frame is open is refused and does not change the latch.
A mid-frame `render.set_brdf_energy` stays in the process model and applies on the next begin.
The frame pipeline key, the GPU-driven colour key and every forward colour module cache include
the latched model, so opaque, transparent and prewarm draws in one frame use one model. Pipelines
already built keep their model until they are rebuilt. `REGIA_BRDF_ENERGY=compensated` sets the
process model before the first frame.

## Errors

| Code | Meaning |
|---|---|
| `brdf_energy_bad_mode` | `mode` is missing, or is not `legacy` or `compensated` |

## From Rust

<!-- ignore-reason: a fragment of a host app; `settings` and `material` are the host's own -->
```rust,ignore
use regia_render::{BrdfEnergy, set_process_brdf_energy};

set_process_brdf_energy(BrdfEnergy::Compensated); // before the renderer builds its pipelines
// Or in the `RenderSettings` the app starts with: `RenderPlugin` reads it at startup and sets the
// process model. preset() keeps its row. A `legacy` profile leaves the process model alone.
settings.profile.brdf_energy = BrdfEnergy::Compensated;

let mut scene = regia_pt::scenes::furnace_sphere(material, 64);
scene.brdf_energy = BrdfEnergy::Compensated; // the path tracer, per scene
```

## Known limits

- Clearcoat, sheen, area emitters and the glass front layer keep their own energy terms. The glass
  module is still keyed by the latched model, so the two models do not share one `GLASS` module.
- Image-light diffuse, probe diffuse and lightmap diffuse stay view-weighted. Only the direct
  thin-film coupling and the lite direct weight evaluate both directions.
