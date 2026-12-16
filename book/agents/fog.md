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

### Agent methods

| Method | Permission | What it does |
|---|---|---|
| `render.get_fog` | read | `{ enabled, mode, start, end, density, height_falloff, base_height, color, sky_inscatter, amounts }`. With `distances: [..]` (up to 64, metres) and `height`, `amounts` holds `[distance, amount]` pairs from the CPU copy of the shaders' formula. `start` and `end` are `null` for the exponential mode. |
| `render.set_fog` | edit_scene | Any of `enabled`, `mode` (`"exponential"` or `"linear"`), `start`, `end`, `color` (`[r, g, b]`), `density`, `height_falloff`, `base_height`, `sky_inscatter`; omitted fields keep their values. Answers `{ before, after }`. Not saved. |

```sh
regia agent call render.set_fog '{"enabled": true, "mode": "linear", "start": 50, "end": 175, "color": [0.212, 0.06, 0.006]}' --project <project>
regia agent call render.get_fog '{"distances": [25, 112.5, 400]}' --project <project>
```

Errors: `F0003` without a `RenderSettings` resource; `F0002` for a linear mode without `start` and
`end`, `end <= start`, a negative `start`, `start` / `end` on an exponential fog, an unknown mode, or a
value of the wrong type (`data.param` names it). A refused call leaves the fog as it was.

What a good linear frame looks like: a surface nearer than `start` keeps its colour exactly, one
past `end` is the fog colour exactly, and the step between is linear in distance (no height
dependence: a hill top and a valley at the same distance get the same amount).

