# Underwater optics, waterline meniscus, wet lens and audio

Going underwater combines five coordinated pieces with one implementation of each (ADR-14253,
ADR-14838, ADR-16507):

1. **Fitted water-optics presets (Swash D2)** — shared spectral RGB absorption and scattering for
   above-water views, underwater fog and the medium pass (`lagoon`, `atlantic`, `emerald`,
   `tropical`), parameterized by `clarity` (`0..=1`). Existing defaults (`WaterLook::default()`,
   `FogSettings::default()`, `UnderwaterFog::default()`) stay unchanged until a preset is applied.
2. **Split-screen waterline and medium pass (Swash D3)** — `UnderwaterMediumGpu` (`BeforePost`
   pass `underwater_medium_lens`) probes the camera's near plane on a 64x36 grid, draws a crisp
   refracting capillary meniscus with a sky/sun rim where the glass cuts the surface, and applies
   closed-form Beer–Lambert absorption and directional Henyey–Greenstein in-scatter below water.
   Above water it skips all GPU work.
3. **Wet camera lens (Swash D1)** — `WaterLensGpu` simulates a draining water film (384x128 upwind
   PDE), up to 320 CPU metaball drops with gravity, variable grip, shed beads and coalescence,
   residual mist, thin-prism refraction and wet-glass sun glare. Reusable for **rain on the lens**
   via `rain_rate` or `spray` without any water body. Dry frames skip all GPU work.
4. **Camera flag, marine snow and underwater audio** — `WaterCamera` tracks submersion from
   `WaterBody` entities (when `WaterSettings.underwater` is on), `WaterVolume` boxes, or forced
   `RenderSettings.fog.underwater`. `UnderwaterOpticsLayer` draws world-anchored marine snow
   particulates; `regia::DefaultPlugins` pushes/removes the `Underwater` audio snapshot on the
   crossing frame.
5. **Caustics, underwater sun shafts and surface from below** — owned solely by
   `regia_terrain::water_body` (`caustics.rs` / `caustics_gpu.rs` / `water_body.wgsl::underside`,
   ADR-2342 / ADR-2432 / ADR-3251 / ADR-15783). Configure shafts via `water.set_caustics` and
   inspect via `water.caustics_stats`; there is no duplicate shaft pass in `regia_render`.

## Fitted water-optics presets

`regia_render::WaterOpticsPreset` (`water_optics(preset, clarity)`):

| Preset | Default clarity | Character |
|---|---|---|
| `lagoon` | `0.70` | Warm coastal lagoon; olive-teal over shallow sand, clear blue at depth (~82 m visibility). |
| `atlantic` | `0.70` | Colder temperate ocean with more suspended particles; blue-grey open water. |
| `emerald` | `0.70` | Yellow-matter coastal water; stronger blue absorption, green open water. |
| `tropical` | `0.85` | Warm, very clear coral-sand cove (> 100 m visibility); bright turquoise over pale coral sand and deep sapphire blue past a reef drop-off. |

`WaterLook::from_optics_preset(preset, clarity)` and `WaterLook::apply_optics(optics)` in
`regia_terrain` apply the same absorption and scattering to a `WaterBody`.

## The underwater flag (`WaterCamera`)

`regia_render::WaterCamera` is updated each tick in `PostUpdate` (`PostUpdateSet::Visibility`):

| Getter | Meaning |
|---|---|
| `is_underwater()` | The active camera eye is under water this tick. |
| `just_entered()` / `just_exited()` / `just_changed()` | True only on the crossing tick. |
| `depth_m()` | Metres below the water surface (`0` when dry or unknown). |
| `surface_height()` | Height of the active surface above the eye, when known. |
| `extinction()` / `medium_color()` | Active Beer–Lambert extinction (1/m) and in-scatter color. |
| `crossings()` | Total waterline crossings since start. |

## Wet lens and rain reuse

`regia_render::WaterLensSettings` drives both surfacing water film/drops and standalone rain:

- Surfacing through a waterline tears the draining film into streaks and running metaball drops,
  fading over `film_life_secs` (default `3.0 s`).
- Setting `rain_rate` (`0..=1`) or calling `water.underwater_set_lens { "spray": 0.6 }` spawns
  drops on dry cameras far from water.
- `clear: true` (or a camera cut when `clear_on_cut` is true) clears the glass immediately.

## Tiers (`UnderwaterOpticsTier::for_preset`)

| Tier | Presets | Marine snow |
|---|---|---|
| `full` | Desktop High, Ultra, Cinematic | full count |
| `reduced` | Desktop Low | half count |
| `no_shafts` | Deck | half count |
| `fog_only` | Mobile Low, Mobile High | none |

## The underwater audio mix

`regia::DefaultPlugins` (client feature) installs `regia::underwater_audio::UnderwaterAudioPlugin`.
It follows the state, not the crossing: on every update the `Underwater` mixer snapshot is active
while `WaterCamera::is_underwater()` is true and `UnderwaterAudio::enabled` is set, and it is removed
otherwise (default World bus low-pass at 700 Hz, World and Ambience reverb sends at -9 dB, 0.25 s
fade). A snapshot that game code pops during a dive is back on the next update. Surfacing removes only
that snapshot from the stack. The name and timing are a contract
([Beach contracts](beach-contracts.md#underwater-mix)).

## Agent methods

| Method | Permission | What it does |
|---|---|---|
| `water.underwater_state` | read | Returns `{ preset, clarity, optics, visibility_m, surface_height, tier, effective_tier, camera, medium, lens, particulates }`. |
| `water.underwater_set_preset` | edit_scene | Sets `preset` (`"lagoon"`, `"atlantic"`, `"emerald"`, `"tropical"` or `null`), optional `clarity` (`0..=1`), `apply_bodies` (default `true`: updates non-lava `WaterBody` looks), and `apply_fog` (default `false`: updates `RenderSettings.fog.underwater`). Answers `{ before, after }`. |
| `water.underwater_set_lens` | edit_scene | Edits `WaterLensSettings` (`enabled`, `rain_rate`, `film_life_secs`, `drain`, `opening`, `glare_strength`, `clear_on_cut`) and triggers one-shot `spray` (`0..=1`) or `clear` (`true`). Answers `{ before, after }`. |
| `water.underwater_set_medium` | edit_scene | Edits `UnderwaterMediumSettings` (`enabled`, `line_width_px`, `bed_reflectance`, `wave_amplitude`, `wave_frequency`, `surface_height`, `custom_optics`). Answers `{ before, after }`. |
| `render.get_underwater` | read | Returns `{ camera, preset, clarity, optics, particulates, surface_height, tier, effective_tier, layer }`. |
| `render.set_underwater` | edit_scene | Edits `UnderwaterOptics` (`preset`, `clarity`, `particulates`, `surface_height`, `tier`). Answers `{ before, after }`. |

```sh
regia agent call water.underwater_set_preset '{"preset": "tropical", "clarity": 0.85}' --project <project>
regia agent call water.underwater_set_medium '{"enabled": true, "line_width_px": 12.0, "bed_reflectance": [0.72, 0.68, 0.56]}' --project <project>
regia agent call water.underwater_set_lens '{"enabled": true, "rain_rate": 0.0}' --project <project>
regia agent call water.underwater_state '{}' --project <project>
regia agent call render.get_underwater '{}' --project <project>
regia agent call render.set_underwater '{"preset": "tropical", "clarity": 0.85}' --project <project>
```

Errors:

- `F0003` (`not_found`) when no `UnderwaterOptics` resource is registered (no `RenderPlugin`).
- `F0002` (`invalid_params`) for unknown fields, out-of-range numbers, unknown preset/tier names,
  or wrong types (`data.param` names the offending field). Refused calls leave state untouched.

## Verification checks

- `cargo test -p regia_render --lib underwater_optics`
- `cargo test -p regia_render --lib underwater_lens`
- `cargo test -p regia_render --lib underwater_medium`
- `cargo test -p regia_render --test underwater_fin`
- `cargo test -p regia_audio --lib underwater`
- `cargo test -p regia --test underwater_audio`
- `cargo test -p regia_agent_render --lib underwater_view`
