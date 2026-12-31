# Distance and height fog

Outdoor haze on the runtime path: fog gets stronger with distance and with depth below a
base height. It runs in linear color, before AgX.

## Formula

Optical depth for the flat-color mode (`sky_inscatter = false`) is evaluated at the point.
`regia::fog::fog_factor` returns the fog amount `1 − exp(−τ)`, not `τ` itself:

```text
τ = distance · density · exp(−height_falloff · (y − base_height))
amount = 1 − exp(−τ)
color = lerp(scene, fog_colour, amount)
```

That is the exponential height fog from Hoffman & Preetham, "Rendering Outdoor Light Scattering"
(GDC 2002). `regia_render::fog` is the CPU copy of this point formula, and the flat branch of
`lab_forward.wgsl` and the terrain shaders (`terrain.wgsl`, scatter, water) use it.

The default aerial mode (`sky_inscatter = true`) instead integrates along the camera-to-surface
segment (`height_fog_optical_depth` in `aerial.wgsl`):

```text
start = density · exp(−height_falloff · (camera.y − base_height))
dh    = surface.y − camera.y
τ     = start · distance · (1 − exp(−height_falloff · dh)) / (height_falloff · dh)
```

(the last factor is 1 when `height_falloff · dh` is near 0). A hand-computed golden for a mesh
must use this form.

## Runtime

Put settings on `RenderSettings.fog` (`FogSettings`). When the LUT sky runs, the frame forces
`FogSettings` off for meshes and terrain and the atmosphere's aerial LUT supplies the haze; use
`VolumetricFogSettings` there. On Earth the LUT sky is `physical_atmosphere` (Desktop High and
Ultra, and only when no studio environment owns the frame). On Mars or an airless world an HDR
single-sample frame uses the LUT sky on every preset. An airless world also forces `FogSettings`
off. On Earth, `FogSettings` applies when that LUT sky is off (Desktop Low, Deck, Mobile, lab).
Extraction copies them onto
`ExtractedFrame` and `FrameScene`, so `MeshRenderer` + `Camera` see them. The default
(`RenderSettings::default().fog`) is `FogSettings::aerial()`: aerial perspective that
in-scatters the horizon sky radiance (`sky_inscatter = true`, optical depth integrated along
the ray; see [The default look](../user-guide/default-look.md)). `FogSettings::default()` is
off, and lab/golden scenes built from `LabScene` stay fog-free. `FogSettings::outdoor_haze()`
is a dense blue-gray flat-color preset.

```rust
use regia::prelude::*;
use regia_render::{FogSettings, RenderProfilePreset, RenderSettings};

fn configure(app: &mut App) {
    // Desktop Low keeps the analytic fog. Desktop High's LUT sky forces `FogSettings` off;
    // use `VolumetricFogSettings` on that preset.
    let mut settings = RenderSettings::from_profile(RenderProfilePreset::DesktopLow);
    settings.fog = FogSettings::outdoor_haze();
    app.insert_resource(settings);
}
```

`params_vec4()` packs `(density, height_falloff, base_height, enabled)` for the GPU.

## What a good frame looks like

Far terrain shifts toward the fog color more than near terrain. A uniform tint is not fog.
Tests reject a near-black frame, a blown-out frame, and a frame where far pixels did not move
more than near ones. Evidence for the heightfield (scatter, one sun cascade, three sun angles,
fog on and off) lives in `docs/evidence/terrain-gaps/`. The noon fog-on PNG is the lavapipe golden.

## Linear distance fog

`FogMode::Linear { start, end }` on `FogSettings::mode` (ADR-11442, partner request R4) is classic distance
fog: clear up to `start` metres from the eye, total at `end`, linear between. Height plays no part,
and `density`, `height_falloff` and `base_height` are ignored. The default mode is
`FogMode::Exponential`, the height fog above, so existing settings draw as before.

```text
amount = clamp((d − start) / (end − start), 0, 1)     d = eye distance
color  = lerp(scene, fog_colour, amount)
```

<!-- ignore-reason: fragment of a host's render setup: `settings` is the game's RenderSettings -->
```rust,ignore
use regia_render::{FogMode, FogSettings, RenderSettings};

fn classic_fog(settings: &mut RenderSettings) {
    settings.fog = FogSettings {
        enabled: true,
        mode: FogMode::Linear { start: 50.0, end: 175.0 }, // metres from the eye
        color: [0.212, 0.060, 0.006],                      // linear, display-referred
        ..FogSettings::default()
    };
    // Or: FogSettings::linear(50.0, 175.0, [0.212, 0.060, 0.006]).
}
```

Every pass that fogs takes the same amount: meshes (opaque, masked and blended, the desktop and the
mobile forward shaders), the shared and offscreen terrain passes, grass, scatter, impostors and
water. The procedural sky takes the amount at the far plane, so past `end` the sky is the fog
colour, as a classic fogged sky dome. With `sky_inscatter` the colour is the horizon sky radiance
instead of the flat colour, as for the height fog.

A linear band is the game's own fog, so it stays on for meshes and terrain when the LUT sky runs
(the exponential fog is turned off there, see Runtime above). The LUT sky's background itself is not
covered by the band: a game that wants its sky in the fog colour on those presets draws a sky dome
mesh, which the band covers like any mesh. The path tracer ignores the band.

`params_vec4()` packs a linear band as `(1 / (end − start), start, 0, 2)`: `w` is 2
(`GPU_FOG_LINEAR_FLAG`) when the band is on, so the shaders' "fog on" test (`w > 0.5`, `x > 0`)
holds and `w > 1.5` selects the band. `end <= start` is treated as a step at `start`
(`LINEAR_FOG_MIN_BAND_M`); a negative `start` is clamped to 0. `linear_fog_amount_packed` is the CPU
copy of the shaders' band.

## Underwater medium

`FogSettings::underwater` (`UnderwaterFog`, ADR-14253) applies a homogeneous water column with
per-channel Beer–Lambert extinction and in-scattering when the view is submerged:

```text
T(d)  = exp(−extinction · d)                       per RGB channel, d = eye distance
color = scene · T(d) + inscatter · (1 − T(d))
```

Red light absorbs faster than green and blue in natural water (default extinction
`[0.45, 0.08, 0.04]` 1/m, in-scatter `[0.02, 0.14, 0.24]`). Every fogging pass evaluates `d` at
its own fragment position — opaque, masked, alpha-blended, subsurface, additive (attenuated by
`T(d)` without in-scatter), terrain, grass, scatter, impostors and water — so a blended quad or
particle underwater is fogged by its own distance rather than the opaque depth behind it. Sky
draws (`fs_sky` and `fs_sky_hdr`) attenuate at the far plane by `T(far)`.

Activate it either per view with `FogSettings::underwater(extinction, color)` (or
`settings.fog.underwater.enabled = true`), or spatially in the ECS runtime by spawning a
`WaterVolume` component (`WaterVolume::new(center, half_extent, extinction, color)`). Any camera
whose eye lies inside a `WaterVolume` automatically activates that volume's medium for its own
view; an explicit `fog.underwater.enabled = true` overrides the volume.

<!-- ignore-reason: fragment of a host's render setup: `settings` is the game's RenderSettings -->
```rust,ignore
use regia_render::{FogSettings, RenderSettings, WaterVolume};

fn configure_underwater(settings: &mut RenderSettings) {
    settings.fog = FogSettings::underwater([0.45, 0.08, 0.04], [0.02, 0.14, 0.24]);
}
```

`params_vec4()` packs an active water column as `(σ_r, σ_g, σ_b, 4)` (`GPU_FOG_UNDERWATER_FLAG`),
and `color_vec4()` packs `(r, g, b, 0)`. `underwater_transmittance_packed` is the CPU mirror of
the shaders' `underwater_transmittance`.

## Airless worlds

`FogSettings::airless` (ADR-14253, default `false`) applies the fog band (`FogMode::Linear` or
`FogMode::Exponential`) to scene geometry only and leaves sky pixels above the horizon unfogged,
so black space, stars and planets remain visible while distant terrain and meshes fade into the
fog band.

<!-- ignore-reason: fragment of a host's render setup: `settings` is the game's RenderSettings -->
```rust,ignore
use regia_render::{FogSettings, RenderSettings};

fn configure_airless(settings: &mut RenderSettings) {
    settings.fog = FogSettings::linear_airless(50.0, 175.0, [0.18, 0.18, 0.20]);
}
```

With `airless = true`, `FogMode::Linear` packs `w = 3` (`GPU_FOG_LINEAR_AIRLESS_FLAG`) so
geometry passes evaluate the linear band as usual while `fs_sky` and `fs_sky_hdr` leave sky
pixels unchanged. `FogSettings`, `FogMode`, `UnderwaterFog` and `WaterVolume` derive `serde`
`Serialize` and `Deserialize` with `#[serde(default)]`, so existing serialized scenes and
settings load with `underwater` disabled and `airless: false`.

### Agent methods

| Method | Permission | What it does |
|---|---|---|
| `render.get_fog` | read | `{ enabled, mode, start, end, density, height_falloff, base_height, color, sky_inscatter, airless, underwater, amounts }`. `underwater` is `{ enabled, extinction, color }`. With `distances: [..]` (up to 64, metres) and `height`, `amounts` holds `[distance, amount]` pairs from the CPU copy of the shaders' formula (luminance-weighted absorption when underwater). `start` and `end` are `null` for the exponential mode. |
| `render.set_fog` | edit_scene | Any of `enabled`, `mode` (`"exponential"` or `"linear"`), `start`, `end`, `color` (`[r, g, b]`), `density`, `height_falloff`, `base_height`, `sky_inscatter`, `airless`, `underwater` (`{ enabled?, extinction?, color? }`); omitted fields keep their values. Answers `{ before, after }`. Not saved. |

```sh
regia agent call render.set_fog '{"enabled": true, "mode": "linear", "start": 50, "end": 175, "color": [0.212, 0.06, 0.006], "airless": true}' --project <project>
regia agent call render.set_fog '{"underwater": {"enabled": true, "extinction": [0.45, 0.08, 0.04], "color": [0.02, 0.14, 0.24]}}' --project <project>
regia agent call render.get_fog '{"distances": [25, 112.5, 400]}' --project <project>
```

Errors: `F0003` without a `RenderSettings` resource; `F0002` for a linear mode without `start` and
`end`, `end <= start`, a negative `start`, `start` / `end` on an exponential fog, an unknown mode,
an unknown `underwater` field, negative or non-finite numbers, or a value of the wrong type
(`data.param` names it). A refused call leaves the fog as it was.

What a good linear frame looks like: a surface nearer than `start` keeps its colour exactly, one
past `end` is the fog colour exactly, and the step between is linear in distance (no height
dependence: a hill top and a valley at the same distance get the same amount). With `airless`
enabled, sky pixels above the horizon are bit-identical to fog-off while terrain is fogged.
With `underwater` enabled, red attenuates faster than blue and a blended quad is fogged by its
own distance rather than the depth behind it.

