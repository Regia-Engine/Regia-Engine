# Material quality levels and the ambient color

Two scene-look controls, ADR-14655.

## Material schemes

A `MaterialScheme` component sits next to a `MeshRenderer` and holds up to four materials, one per quality
level: **high**, **medium**, **low** and **lowest**. The renderer keeps one level for the whole frame; every
schemed mesh draws the material its scheme gives for that level. A game can ship a detailed material for
strong GPUs and a cheaper one (no parallax, fewer textures, a masked instead of a blended surface) for weak
ones, without swapping components by hand.

<!-- ignore-reason: `commands` and `rock` are the game system's own `Commands` and entity -->
```rust,ignore
use std::sync::Arc;
use regia_render::{CpuMaterial, MaterialQualityLevel, MaterialScheme};

let detailed: Arc<CpuMaterial> = Arc::new(CpuMaterial::default());
let cheap: Arc<CpuMaterial> = Arc::new(CpuMaterial::default());
let scheme = MaterialScheme::default()
    .with(MaterialQualityLevel::High, detailed)
    .with(MaterialQualityLevel::Low, cheap);
commands.entity(rock).insert(scheme);
```

- **Empty slots.** A level with no material of its own draws the nearest filled level of higher quality;
  only when nothing above it is filled does it take the nearest lower one. With only high and low filled,
  medium draws high and lowest draws low. A scheme with every slot empty draws the `MeshRenderer`'s own
  material and logs one warning for that entity.
- **When it applies.** The level is read when the frame is extracted, so a change shows on the next frame.
  The swap happens before LOD selection, render overrides, shading side tables and culling, so every pass
  (color, depth, shadows, decals, GI) draws the same material, and a per-entity `RenderOverride` (tint,
  ghost, x-ray) applies to whichever slot draws.
- **Cost.** Each entity's resolved material is cached. While the level and the scheme are unchanged, a frame
  resolves nothing; it only points the extracted meshes at the cached materials.
- **Following shadows.** `FrameRenderer::set_material_scheme_follows_shadows(true)` takes the level from the
  profile's sun shadows instead: no shadow map or no cascades is lowest, one cascade low, two medium, three
  or more high (`level_for_shadow_profile`). The held level is kept for when following is turned off.
- **Warming.** The ordinary pipeline warm covers what the frame draws, so only the active level is warm. To
  switch without building pipelines on the frame thread, warm the other levels first:
  `FrameRenderer::prewarm_material_scheme(device, mesh, scheme, levels)`, or insert a
  `MaterialQualityPrewarm { levels }` resource (served on the next frame with a render device).
  `MaterialQualityStats::pipelines_since_level_change` is 0 after a switch to a warmed level.
- **Per view.** A render-to-texture camera can draw schemes at its own level, for that view only:
  `TextureViewSettings { material_level: Some(MaterialQualityLevel::Low), .. }`, or
  `TextureViewSettings::with_texture(size).low_detail()` (a scope or lens picture with the low-detail
  materials while the window keeps its own, ADR-16463). The window and the other views are unchanged.
  `view_material_swaps` in `render.material_quality` (`TextureViewStats::material_swaps`) counts the meshes
  the last rendered views drew with their own level. Warm that level with `MaterialQualityPrewarm` too:
  the view warm covers the window's level only.
- In Rust: `FrameRenderer::set_material_scheme_level(MaterialQualityLevel::Low)` (through
  `RuntimeRenderer`); `material_scheme_level()` reads it back. `MaterialQualityStats` holds the counters.

| Method | Permission | What it does |
|---|---|---|
| `render.material_quality` | read | `{ level, follow_shadows, drawn_level, schemed_entities, meshes_swapped, empty_schemes, resolutions, level_changes, pipelines_since_level_change, view_material_swaps, prewarm }`. |
| `render.set_material_quality` | edit_scene | `{ level?, follow_shadows? }` (at least one); answers `{ before, after }`. |
| `render.prewarm_material_quality` | edit_scene | `{ levels: [...] }`; queues a warm of every drawn schemed mesh at those levels; answers `{ queued }`. |

```sh
regia agent call render.material_quality '{}' --project <project>
regia agent call render.prewarm_material_quality '{"levels": ["high", "low"]}' --project <project>
regia agent call render.set_material_quality '{"level": "low"}' --project <project>
regia agent call render.set_material_quality '{"follow_shadows": true}' --project <project>
```

`resolutions` counts slot lookups by the slot that answered (`high`, `medium`, `low`, `lowest`); it grows only
when the level changes or a scheme is edited. `render.set_material_quality` changes the renderer's level for
this session. The saved selection is `MaterialQualityScheme.selected` (see below); that call does not rewrite it.

## Ambient color

A frame without image-based lighting lights its surfaces with a **flat ambient** (`ambient_lux`). By default
its color comes from a procedural sky: blue from above, a darker ground color from below.
`Environment::ambient_color` replaces that with one color of your own, so the shadows of a scene without an
environment map can be any hue, evenly from every direction.

<!-- ignore-reason: `world` is the game's own `World` -->
```rust,ignore
use regia_render::Environment;

let env = Environment::new(false, 18_000.0).with_ambient_color(Some([0.0, 0.0, 1.0]));
world.insert_resource(env);
```

- `None` (the default) keeps the sky's colors, so existing scenes are unchanged.
- With `[0, 0, 1]` and image-based lighting off, a white surface in shadow reads blue only.
- The [ambient tint](ambient-tint.md) still multiplies the color; with a color set, the sky gradient is gone,
  so the tint scales a flat color.
- Channels clamp to 0-16 in the renderer; a non-finite channel is read as 1. The agent refuses negative ones.
- It applies from the next frame, everywhere the flat ambient lights: the forward and lite forward shaders,
  the irradiance probes' flat sky, ray-traced reflections and terrain. A held static screen is redrawn when
  the color changes. With image-based lighting on there is no flat ambient and the color has no effect.
- `Environment` is `#[non_exhaustive]`: build it with `Environment::new(ibl, ambient_lux)` and the
  `with_double_sided` / `with_ambient_color` builders, or start from `Environment::default()`.
- In Rust: `FrameRenderer::set_ambient_color(Some(rgb))` sets the renderer's copy directly; the ECS extract
  overwrites it from `Environment` every frame.

| Method | Permission | What it does |
|---|---|---|
| `render.get_ambient_color` | read | `{ rgb, drawn_rgb, ibl, max }`; `rgb` is `null` for the sky's colors. |
| `render.set_ambient_color` | edit_scene | `{ rgb: [r, g, b] }` or `{ rgb: null }`; sets `Environment::ambient_color`; answers `{ before, after }`. |

```sh
regia agent call render.get_ambient_color '{}' --project <project>
regia agent call render.set_ambient_color '{"rgb": [0.0, 0.0, 1.0]}' --project <project>
regia agent call render.set_ambient_color '{"rgb": null}' --project <project>
```

## Saved quality scheme

`MaterialQualityScheme` (`regia_matgraph::quality`, format version 1) is the scene and editor selection.
A scene file stores it in `resources` under `regia_matgraph::quality::MaterialQualityScheme`. The fields are
`selected` (`high`, `medium`, `low`, or `lowest`) and one render tier for each level. The default is two
branches: high and medium compile `DesktopHigh`, low and lowest compile `MobileLow`. Replacing the document
validates it first. An unknown level, an unknown tier, or a newer `format_version` leaves the previous scheme
in place.

`editor.matgraph_compile` takes `level` (compile that level's tier), `preview` (answer `preview_levels` with
each level, its tier and its pipeline key) and `quality` (an object `{ selected?, high?, medium?, low?,
lowest? }` applied only when the result validates). If `tier` and `level` name different tiers, the call is
refused and nothing is compiled. The material graph panel's Quality combo labels the tier for the chosen
level. `material.compile` takes optional `tier` (the same render-tier names). An unknown tier is
`invalid_params` (`F0002`).

`quality_level_branch_node(level, high, low)` builds a render-graph node (`id` `material-quality-branch`).
High and medium record the `high` callback and list pipeline `quality-branch-high`. Low and lowest record
`low` and list `quality-branch-low`.

The cook writes `COOKED_MATGRAPH_VERSION` 2: one permutation per distinct render-tier switch set, plus
`level_branches` from this scheme. A version 1 cooked payload migrates to one permutation listed for every
tier and selects `high`. `regia_project_upgrade::upgrade_project::migrate_cooked_matgraph` loads and writes
that payload. A newer cooked version is refused before the body is decoded, and bytes after the
payload do not decode. A shipped game draws the permutation `selected_level` names; `permutations.json`
lists that permutation's code, so the runtime permutation guard admits it
([Shader-permutation policy](permutation-policy.md)).

Per-entity `MaterialScheme` slots (`Arc<CpuMaterial>`, up to four) are still built in code. They are live
materials, not the saved scheme.

## Known limits

- Per-entity `MaterialScheme` slots are still added from code. The saved scheme stores a selected level and
  four render-tier names, not those live materials.
- `render.set_material_quality` does not write `MaterialQualityScheme` back into the scene file.
- The offline path tracer (`regia_pt`) lights its uniform sky with the sky's colors, not the ambient color.

## Errors

- `F0003` (not found): the app has no runtime renderer.
- `invalid_params` (`F0002`): an unknown level, a non-boolean `follow_shadows`, neither field given, an empty
  `levels`, or an `rgb` that is not `null` or three numbers of 0 or more.
