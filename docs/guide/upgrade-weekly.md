# Upgrading a project from v0.9.1 to the weekly releases

This guide covers what changes for a project made with v0.9.1 when it moves to the weekly releases. A weekly has a date
as its tag (`YYYY.MM.DD`); the first is `2026.12.31` ([how releases work](../versions.md#how-releases-work)). The
v0.8 guide (`docs/guide/upgrade-v08.md`) covers the move from v0.7.x.

Most games need three things: run `regia upgrade-project --write`, cook again, and add `..Default::default()` to a few
struct literals. Sections 1 to 4 cover files and the network, section 5 lists every public API change by crate, and
section 6 lists behavior that changed without a compile error.

The xtask test `weekly_guide_truth` checks that this guide names every format step since
`docs/formats/format-hashes-v0.9.1.ron` and every row added to `docs/api-snapshots/BREAKING.md` since v0.9.1
(ADR-17238).

## 1. The steps

1. Commit or back up the project. `regia upgrade-project --write` keeps a `<file>.bak` next to each file it rewrites.
   `--backup <dir>` also copies the project's source files to a dated folder first.
2. Point the project at the weekly:
   - **Engine folder:** unpack the weekly and pass `--engine path:<engine dir>` in the next two steps.
   - **Git dependency:** pass `--engine git:<engine url>#2026.12.31` in the next two steps, with the tag of the weekly
     whose `regia` you run. `--write` then changes the `tag` of every engine dependency and of the engine lines under
     `[patch.crates-io]`:

     ```toml
     regia = { git = "<engine url>", tag = "2026.12.31" }
     ```

     The tag of another weekly, older or newer, is refused with `engine_source_version_mismatch`: run the `regia` of
     the weekly you move to. A tag that is not a real date in this form, such as `2026.13.40` or `2026.1.2`, is
     refused with `engine_tag_invalid`. A `regia` you built from source without `REGIA_SNAPSHOT_TAG` does not know its
     own date tag, so it accepts the tag with the warning `engine_tag_unverified`.

     You can also change the tags by hand. The warning `engine_pin_stale` then means that the pin is an older weekly
     than the `regia` you run.
3. Dry run: `regia upgrade-project --project <dir>` (add `--json` for a machine-readable list). It lists every file it
   recognizes with its version and whether it is current, will be migrated, or has an error.
4. Upgrade: `regia upgrade-project --project <dir> --write`. A second `--write` changes nothing. It also adds missing
   engine lines to the root `[patch.crates-io]` table.
5. Fix compile errors with section 5. No tool rewrites Rust source for you; `--write` changes project files only.
6. Cook again with `regia cook`, and package again with `regia package`.
7. Rebuild and release every client and server together (section 4).

An older engine cannot read files written by a weekly. Do not hand upgraded files back to a v0.9.1 build.

### Moving from one weekly to the next

Run the same steps for each weekly you move to. A deprecated item stays for at least 90 days after the weekly that
deprecates it, and the release notes announce its removal at least 30 days ahead
(deprecation window). The changes in section 5 were made before the first weekly and had no
deprecation period. Section 7 lists what is deprecated now.

## 2. Source files `regia upgrade-project --write` rewrites

Each format moved one version step. In every row, "version number only" means that your data stays the same.

| Format | v0.9.1 → weekly | What changes | What to do |
|---|---|---|---|
| `aircraft` (`.aircraft.ron`) | 1 → 2 | Optional `effects` (downwash, ground effect, compressibility and stall hysteresis) and an optional `propeller` on an engine (ADR-16843) | Run `--write` (version number only). A version 1 file that already has one of the new fields is refused |
| `atlas` (`.atlas.ron`) | 1 → 2 | Optional `filter` for the atlas, `nearest` or `linear`, and an optional `normal` image per sprite (ADR-15277) | Run `--write` (version number only) |
| `audiopatch` (`.audiopatch.ron`) | 3 → 4 | Optional `derivative` on a parameter: the parameter follows the rate of change of another one (ADR-15952) | Run `--write` (version number only; comments are kept). A file that names `derivative` below version 4 is refused |
| `cue` (`.cue.ron`) | 3 → 4 | New steal policy `Random` (ADR-16443) | Run `--write` (version number only; comments are kept). A file that names `Random` below version 4 is refused |
| `input-overrides` (`user://input_overrides.ron`, `user://input_profiles/<name>.ron`) | 3 → 4 | Mouse-wheel sources and raw joystick axes and buttons | Nothing: a player's file is upgraded when it loads. A version 5 file from a development build is refused and renamed to `.bad-<n>`, so that player starts from the default bindings |
| `launch-profiles` (`config/launch_profiles.ron`) | 1 → 2 | New launch target `External`, with `program`, `working_directory` and `environment` (ADR-16404) | Run `--write` |
| `luamod` (`luamod.ron`) | 1 → 2 | Optional `parallel_tick` (ADR-16075) | Run `--write` (version number only) |
| `material` (`.material.ron`) | 8 → 9 | Optional `real_size_mm`, `card_maps` (ADR-15797), `mesh_blend_px` (ADR-16524), `silhouette_pom` (ADR-16683), `weathering` and `bent_normal_map` (ADR-16670) | Run `--write`, then cook. A version 8 file that already sets one of these fields is refused |
| `matgraph` (`.matgraph.ron`) | 7 → 8 | Optional `domain`, for graphs that draw particles (ADR-16099) | Run `--write` (version number only) |
| `meta` (`<asset>.meta`) | 4 → 5 | New static-mesh import setting `attach_points`: a list of `(name, position, rotation)` (ADR-16599) | Run `--write`. Your other settings are kept. An `attach_points` entry in a version 4 file, which v0.9.1 ignored, is removed |
| `net-settings` (`config/net.ron`) | 5 → 6 | `prediction.input_delay` (off by default, ADR-16447), `prediction.tiered` (off by default, ADR-16727, ADR-17340), `session.predict_on_rules_mismatch` (`true` by default, ADR-17195), and `session.rules_transfer_max_bytes` (ADR-17231) | Run `--write` |
| `post-volume` (inside `.level.ron` and `.prefab.ron`) | 3 → 4 | Photographic grade: curves, color mixer, wheels and local tone. New tonemap `None` | Run `--write`. The new fields start neutral |
| `retarget` (`.retarget.ron`) | 2 → 3 | Optional `solver` and `foot_plant` (ADR-16900) | Run `--write` (version number only). The default solver gives the v0.9.1 result |
| `server-toml` (`server.toml`) | 4 → 5 | `[net] port_mapping`, `true` by default (ADR-15967) | Run `--write`. Set it to `false` if the server must not ask the router to open a port |
| `spring` (`.spring.ron`) | 1 → 2 | Optional `joint_limits`: `joint`, `cone_half_angle`, `twist_min`, `twist_max`, in radians (ADR-15797) | Run `--write` (version number only) |
| `terrain-layers` (`.terrain.layers.ron`) | 5 → 6 | Optional `aspect` and `curvature` filters per layer (ADR-16307, ADR-16314) | Run `--write` (version number only) |
| `terrain-mesh-layers` (`<map>.meshlayers.ron`, `<map>.passages.ron`) | 2 → 3 | Optional `voxel_volumes` and `voxel_seam_mm`: boxes of ground the simulation can dig (ADR-16872) | Run `--write` (version number only) |
| `terrain-raster-descriptor` (`<heightfield>.raster.json`) | 1 → 2 | `missing_data`: `refuse` or `holes` (ADR-16594) | Run `--write`. The new field is `refuse`, which is the v0.9.1 behavior |
| `tilemap` (`.tilemap.ron`) | 3 → 4 | Optional `properties` from a Tiled tileset, such as `regia.filter` and `regia.normal_image` (ADR-15277) | Run `--write` (version number only), then cook again |
| `validation` (`config/validation.ron`) | 1 → 2 | `write_check: (mode: Report, block_play_on: Error)` checks files as they are saved (ADR-16449) | Run `--write` |
| `vehicle-audio` (`.vehicleaudio.ron`) | 1 → 2 | Optional `boost`, `turbo`, `lift`, `crackle`, `blow_off` and `rate_triggers`, all off by default (ADR-17355) | Run `--write` (version number only; comments are kept). A version 1 file that names one of the new fields is refused |
| `vfx` (`.vfx.ron`) | 9 → 10 | Spawn shape `Ring`, `ground_follow`, particle `texture`, `uv_rects`, `material` and `graph`, premultiplied blend (ADR-16077, ADR-16083, ADR-16099) | Run `--write`. A version 9 file that names one of the new fields is refused |
| `weather` (`config/weather.ron`) | 1 → 2 | Dust, ash and custom particulates | Run `--write` (version number only) |

New source formats, all at version 1. There is nothing to migrate:

- `corridor` (`.corridor.ron`): cut and fill along a spline, for roads and rails (ADR-16089).
- `crowd-archetype` (`.crowdarchetype.ron`), `crowd-brain` (`.crowdbrain.ron`), `crowd-motion-tree`
  (`.motiontree.ron`) and `crowd-place` (`.crowdplace.ron`): crowds written by a tool (ADR-16641). `regia crowd check`
  checks them; nothing plays them yet.
- `geometry-graph` (`.geonodes.json`): node graphs that build a mesh at run time (ADR-15480).
- `gaussian-splat` (`.gsplat`): a captured scene stored as Gaussian splats (ADR-15477).
- `garment` (`.garment.ron`): simulated clothing with its fabric and attachments (ADR-16642).
- `groom` (`.groom.ron`): guide curves, root bindings and strand settings for hair and fur (ADR-15803).
- `macro` (`.macro.ron`): recorded editor commands that play back as one undo entry (ADR-15264).
- `mocap-keypoints` (`<name>.keypoints.json`), `mocap-weights` (`<name>.mocapweights.ron`) and `mocap-lifter`
  (`<name>.mocaplift`): body points found in a video, the list of approved network weights, and the weights that lift the
  points to 3D, for motion capture from video (ADR-17670).
- `terrain-layer-rules` (`.layerrules.ron`): rules that paint terrain layers (ADR-16093).
- `tune` (`.tune.ron`): presets for live tuning dials (ADR-16389).
- `voxel-field` (`<map>.voxfield`): the voxel volumes of a map, written by the terrain cook (ADR-16833). `regia voxel hash`
  checks one; the running game does not load it yet.
- `wfc-tileset` (`.wfctiles.ron`): socket tile sets for wave function collapse (ADR-15572).
- `terrain-watercarves` (`<map>.terrain.watercarves`): which ground each water carve owns (ADR-16677). The editor writes
  it with the level; commit it with the level.

`mesh-paint` (the `MeshPaint` component inside `.level.ron` and `.prefab.ron`) now carries a version, 1 (ADR-16676). Paint
from v0.9.1 loads unchanged and `--write` stamps the version. Open and save the level in the editor before you cook, so
the paint also gets the vertex positions that match it to a changed model.

Two formats matter only inside the engine repository, not in a game project:

| Format | v0.9.1 → weekly | What changes |
|---|---|---|
| `agent-task` | 1 → 2 | The engine's agent evaluation tasks |
| `template-descriptor` (`template.ron`) | New, version 1 | Describes a project template (ADR-15290) |

## 3. Cooked files, recordings and editor files

| Format | v0.9.1 → weekly | What to do |
|---|---|---|
| `animedit` (`.animedit.ron`) | 2 → 3 | Run `--write`. Adds optional tangent modes and handle weights per key (ADR-15570). Curves without them keep their shape |
| `cooked-mesh` | 3 → 4 | Versions 1 to 3 still load. Cook a mesh again to give it a second UV set (ADR-16579), deform weights from the glTF attribute `_DEFORM` (ADR-15400) or curvatures from `CURVATURE` (ADR-16822) |
| `editor-layout` (`.regia/editor_layout.ron`, `layouts/<name>.editor_layout.ron`) | 4 → 5 | Nothing: an older layout still loads, and `--write` changes only its version number. The layout now also keeps closed tabs, the grid, the motion-database window and pinned Inspectors (ADR-15815) |
| `editor-keymap` | 1 → 2 | Nothing: a version 1 keymap still loads. The new optional `mouse` map holds mouse shortcuts. v0.9.1 cannot read a version 2 keymap |
| `gpu-mesh` | 3 → 4 | Cook source meshes again for the new layout |
| `hlod-voxels` (`.wvoxels`) | 1 → 2 | Version 1 still loads. Cook the level again to use tree crowns or a canopy skin for far scatter (ADR-16415, ADR-16649) |
| `motiondb` (`.motiondb.ron`) | 2 → 3 | Run `--write`. Adds optional per-clip `custom_features` (ADR-15797). |
| `motiondb-cooked` | 4 → 5 | Versions 1 to 4 still load. Cook again to store custom feature channels (ADR-15976) |
| `render-job` (`.render_job.ron`) | 4 → 5 | Run `--write`. Adds optional `camera`, `exposure_ev` and `setup` (ADR-17263). A version 4 job renders as before |
| `save` | 2 → 3 | Older saves still load, and `--write` rewrites the ones in the project. An entity spawned during play keeps its id in the save, so things attached to it are attached again after a load (ADR-16582). v0.9.1 cannot read a version 3 save |

- Cooked materials move to version 12. Older cooked materials (versions 4 to 11) still load. Cook again to use the new
  material fields.
- Cooked material graphs move to version 2, with one permutation per render tier (ADR-15812). Version 1 still loads.
  Cook again to get the permutations.
- `canopy-crowns` (version 1) holds the simplified trees that stand in for far scatter (ADR-16649). The level cook writes
  it when the project asks for crowns.
- `media-catalog` (`config/media_catalog.ron`, version 1) records the project's media folders and files with their size
  and hash, so that files that moved can be found again (ADR-16868). `assets.media_scan` writes it. Commit it.
- `playtest-telemetry` (`.rgnt`, version 1) is a new recording of a playtest (ADR-16174).
- `history-markers` (`.regia/history/markers.ron`, version 1) holds named points in the editor's undo history
  (ADR-16448). It belongs to one machine, so keep it out of version control.
- `crowd-bake` (`.crowdbake.bin`, version 1) holds the baked clip and impostor textures of a crowd archetype
  (ADR-16641).
- `collab-session-log` (`.regia/collab/sessions/<epoch>.jsonl`, version 1) is an optional log of a co-editing session,
  written by the host only (ADR-15621). It holds method names, entity ids and asset hashes, not asset contents.
- `meshbake` (`.meshbake.ron`, version 1) records which meshes a mesh-map bake read, and `mbk1` (`.mbk`, version 1)
  holds a baked map with 16-bit or floating point data (ADR-15461). `meshbakebatch` (JSON, version 1) lists the bakes of
  a batch (ADR-16813).
- `mesh-paint` (version 1) is the version that painted meshes in level files now carry, with the data that fits the
  paint to a mesh whose vertices changed (ADR-16676). Paint without a version still loads, and `--write` rewrites it.
- `project-save` (`.regia/guarded/manifest.project-save.ron`), `project-lock` (`owner.project-lock.ron`) and
  `project-undo` (`pending.project-undo.ron`), all version 1, keep a save whole when the editor stops halfway or two
  editors open one project (ADR-15973).
- `regiabundle` (`.regiabundle`, version 1) packs a hand-off to another person or tool into one file.
- `webvg-pack` (`<id>.vgpack`, version 1) is an experimental cooked file of compressed mesh pages for the web player
  (ADR-15788). A cook writes it only when `emit_webvg_pack` is on. The `.fmlt` beside it does not change.
- `web-scene` (`regia-web-scene.json`, version 1) is the scene index in a web page pack, written by
  `regia package --target web` (ADR-17446).
- `release-evidence` (`release-evidence.json`, version 1) records which release scenarios passed on which files
  (ADR-16774). `regia release evidence record` writes it beside a release.
- `take-record` (`<take stem>.take.json`, version 1) describes a live-captured take: codec, size, drops and the input
  recording (ADR-16647). `capture.stop` writes it beside the take.

`regia upgrade-project` has nothing to rewrite in these new files.

## 4. The network wire

Release clients and servers together. The rules below matter if you cannot.

- The `regia_net` protocol is version 6 and still accepts version 4 peers. The wire version stays 7. Version 6 lets a
  client report its first visible frame of a level (ADR-17438). An older peer never owes the report and counts as ready.
- `range-delta` (version 1) and `handoff-route` (version 2) are new wire formats, not files. `range-delta` sends only
  the changed byte ranges of a snapshot (ADR-16100). `handoff-route` adds a relay route to a live hand-off
  announcement (ADR-16153). A v0.9.1 client refuses an announcement that carries a relay route.
- `compressed-payload` (version 1) is a new wire format: a server compresses a large reliable message for a client that
  says it accepts it (ADR-16964). A v0.9.1 client never says so, so it is never sent one.
- `ExternalReplication` now compresses the packets it sends to a client that is joining. A v0.9.1 decoder answers
  `SnapshotError::UnsupportedVersion { got: 3 }`. Raise your game's protocol version so that old clients are refused at
  the handshake, or turn compression off:

  ```rust,ignore
  // Off: no compression and no join bandwidth cap, as in v0.9.1.
  replication.set_join_pacing(JoinPacing::OFF)?;
  ```

- The text of a version refusal changed. Do not compare strings; read the reason:

  ```rust,ignore
  if let Some(reason) = client.refusal() {
      show_refusal(reason);
  }
  ```

## 5. API changes by crate

Three patterns cover most of this section.

**A struct gained fields.** Code that only reads the struct still compiles. A struct literal has to fill the rest:

```rust,ignore
// Old
let fog = FogSettings { enabled: true, mode, density, height_falloff, base_height, color, sky_inscatter };
// New
let fog = FogSettings { enabled: true, density, ..Default::default() };
```

In the tables below, "spread" means this change. Where a type has no `Default`, the row says what to use.

**An enum gained variants.** A `match` that lists every variant needs a new arm, or `_ => ...`. Enums marked
`#[non_exhaustive]` always need the `_` arm, and later variants will not break your code again.

**An engine system gained parameters.** Nothing changes if you add the engine's plugins. Only code that calls the
system function directly, or wraps it, has to pass the new parameters. Prefer ordering against the engine's system
sets.

### regia

`audio_listener::publish_active_camera` has new parameters for the camera rig and the hover craft (ADR-15952). The
default plugins add it, so only code that calls the system directly changes.

The `lua` re-export, `logic_bridge::route_lua_events` and `logic_bridge::LogicLuaUnrouted` (with
`logic_bridge::LogicLuaUnrouted impl Debug`, `logic_bridge::LogicLuaUnrouted impl Default` and
`logic_bridge::LogicLuaUnrouted impl Resource`) now exist with the feature `lua` or the feature `luau` (ADR-17271). A
project that enables `lua` changes nothing. The `logic_bridge` items also need `logic`.

### regia_agent

| Item | What changed | What to do |
|---|---|---|
| `review::ReviewQueue` | `stamp` is a `regia_core::file_stamp::FileIdentity` instead of a time and a size (ADR-16777) | Compare it with `FileIdentity::of(path)` |

The result of `net.play_feel` gained `soak_report`, which is `null` when no soak test has run (ADR-17233), and
`interp_dilated_frames`, `interp_hitches_detected`, `rules_transfer` and `shared_base`. `soak_report` has
`dilated_frames` and `hitches_detected`. A client that rejects unknown keys has to accept them.

`render_job::RenderJob` gained `camera`, `exposure_ev` and `setup` (ADR-17263). It has no `Default`: `None`, `None` and
`Vec::new()` keep the old behavior.

`seeing_marks::MarkView` and `seeing_overlays::OverlayView` gained `up` (ADR-17485): `[0.0, 1.0, 0.0]` is a level
camera.

`toolsets::McpSettings` gained `full_schemas` and `max_reply_bytes` (ADR-16775), after `compact` (ADR-15305): spread.
A tool reply over 64 KiB now comes in parts, which `reply_page` reads. `--max-reply-bytes` raises the limit.

The private fields of `RenderOutBoard` changed (ADR-16903), so there is nothing to change.

`server::Server` gained `binding`: start one with `server::start` or `server::start_at`. The fields of
`server::ConnectionLease` are private, as before, so there is nothing to change.

`MeshBakeHook` gained `batch`, which runs mesh-map batches (ADR-16813). A host that installs the hook sets it to
`regia_asset_pipeline::mesh_map_bake::agent_bake_batch`.

`server::RequestLifecycle` gained `around`, which runs the handler (ADR-16776). A host that builds the struct sets it to a
function that runs the call once and returns its result.

`PlantExportHook` gained `load_plant`, which loads an exported plant for `scatter.impostor_check` (ADR-16896). A host
that installs the hook sets it to `regia_asset_pipeline::plant_import::host_load_plant`.

Four methods refuse input that they took before:

| Method | What it refuses now | Answer |
|---|---|---|
| `ai.formation_set` | A formation asset outside the project, or one over 1 MiB | `path_outside_project`, `invalid_asset` |
| `curves.export` | `write: true` with a `format` other than the file's own | `bad_value` |
| `level.export_bake` | A bundle root on a network path in the bake's stamp; `level.get_baked_gi` reports it as the reason a bake is stale | `export_path_invalid` |
| `physics.debris_replay` | A replay longer than 65,536 ticks or 64 impacts; higher values of `max_ticks` and `max_impacts` count as these | `debris_tick_budget`, `debris_collision_budget` |

### regia_render

New fields:

| Item | New fields | Change |
|---|---|---|
| `RenderProfile` | `parallel_encode`, `mesh_blend`, `max_planar_reflectors`, `lava_heat_haze`, `silhouette_pom` | `..RenderProfile::from_preset(preset)` |
| `FrameQuality` | `parallel_encode`, `mesh_blend`, `silhouette_pom` | Spread |
| `TerrainBudget` | `grass_grounding` | Start from a preset's budget; `false` is the old look |
| `LabMaterial` | `card_maps`, `season_remap`, `sky_mesh`, `mesh_blend_px`, `real_size_mm`, `uv_tile_grid`, `height_map_16`, `weathering`, `weathering_mask`, `bent_normal_map` | `..LabMaterial::EMPTY` |
| `StandardMaterial` | `real_size_mm` | Spread (`None` keeps the v0.9.1 scale) |
| `HardSurfaceFactors` | Second detail layer: `detail_uv_scale_b`, and the slope, height and triplanar pairs. Silhouette parallax: `pom_fade_start`, `pom_fade_end`, `pom_opt_in`, `pom_clip_mask` | `..HardSurfaceFactors::OFF` |
| `hard_surface::AuthoredSurfaceMaps` | `height_map_16`, `weathering_mask`, `bent_normal` | Spread |
| `PostSettings` | `lens_weather`, `lens_glare` | Spread |
| `MotionBlur` | `max_blur_fraction` | Spread (the default is the v0.9.1 limit) |
| `PostOverrides` | One `Option` per photographic grade control | Spread (`None` keeps the camera's value) |
| `ColorGrade` | `photo` | Spread |
| `EyeShading` | `tear_roughness`, `tear_weight`, `meniscus_strength`, `meniscus_v`, `meniscus_width` | Spread |
| `PlanarReflectionSettings` | `reduced_quality`, `roughness_blur` | Spread |
| `FogSettings` | `underwater`, `airless` | Spread |
| `VolumetricFogSettings` | `max_distance_m` | Spread |
| `CloudSettings` | `droplet_diameter_um` | Spread |
| `OutdoorParams` | `sky_flash` | Spread |
| `DdgiSettings` | `moving_caster_frames`, `moving_caster_hysteresis` | Spread |
| `BakedGiSettings` | `extra_sun_scale` | Spread (`1.0` is as baked) |
| `gi_denoise::GiDenoiseSettings` | `fast_frames`, `fast_band`, `fast_floor`, `fast_restart`, `confidence`, `confidence_divisor`, `confidence_passes`, `confidence_sensitivity` | Spread |
| `TextureViewSettings` | `material_level` | Spread |
| `ExtractedFrame` | `weathering`, `water_volumes`, `resolution_reason`, `probe_updates_per_frame`, `matcap_source`, `view_ups`, `mesh_curvatures` | Spread |
| `AdapterProfile` | `total_ram_mib`, `ios`, `ios_simulator` | No `Default`: name the fields (`None`, `false`, `false`) |
| `FrameExtent` | `resolution_reason` | No `Default`: name the field |
| `cooked_model::CookedModelDraws` | `uv1s` | Spread |
| `cooked_model::CookedModelLodPart` | `uv1` | No `Default`: an empty list for a mesh without a second UV set |
| `restir_gi::RestirGiInputs` | `hit_records`, `hit_indices`, `hit_vertices` | Pass `records`, `indices` and `vertices` from the scene's `GpuRtHitBuffers::bindings()` |

Fields added to results that the engine fills in and you read: `DrawListStats` (`overrides`), `GpuTimings`
(`canopy_medium_fill_ms`, `canopy_medium_derive_ms`, `gi_confidence_stages_ms`, `gi_temporal_ms`), `HitchFrame` and `HitchSpike` (`acquire_ms`, `present_ms`),
`TextureViewStats` (`material_swaps`), `ShadowCacheReport` (`extra_cascades_drawn`, `extra_cascades_skipped`,
`extra_dirty_pages`, `shared_per_extra_cascade`), `foliage_dynamics::tiers::FoliageGpuMs` (`measured`),
`restir_gi::RestirGiWork` (`retrace_rays`, `retrace_samples`, `retrace_changed`),
`gi_denoise::scenario::GiDenoiseReport` (four `moving_shadow_*` fields, `settle_frames`, `mean_confidence`, `retraces`,
`gpu_ms`, `confidence_gpu_ms`) and `gi_denoise::scenario::GiScenario` (`shadow_speed`, `light_from`, `light_to`). If a test builds one by hand, name the new fields or spread the types that have a `Default`.

New variants:

| Item | Change |
|---|---|
| `Reflection` | `Planar` gained `reduced_quality: bool` and `roughness_blur: f32` |
| `TonemapOperator` | New `None`; now `#[non_exhaustive]` |
| `DetailUv` | New `MeshUv1`; now `#[non_exhaustive]` |
| `GraphSlot` | New `BeforeBlended`; now `#[non_exhaustive]` |
| `ForwardFamily` | New `DetailUv1` and `Weathering`. `ForwardFamily::EVERY` has 12 entries (was 10) |
| `DebugViewMode` | New `Matcap` |
| `web_game::LowPipelineKind` | New `ShadowSkinnedMasked`. `web_game::LowPipelineKind::ALL` has 11 entries (was 10) |
| `restir_di::cpu::Candidates` | New `Power(&LightTree)` and `Tree(&LightTree)` |
| `gi_denoise::scenario::GiScenarioKind` | New `MovingShadow`. `gi_denoise::scenario::GiScenarioKind::ALL` has 5 entries (was 4) |
| `gi_denoise::GiDenoiseError` | New `ConfidenceUnsupported(String)` |

The trait `gi_denoise::GiDenoise` has four more required methods (ADR-16883, ADR-16976): `denoise_demodulated_frame`,
`denoise_settings`, `denoise_retraced_frame` and `last_confidence`. A type of your own that implements it has to add
them; one without history confidence calls `denoise_frame` for a retraced frame and returns `Ok(None)` as its confidence.

```rust,ignore
// Old
let reflection = Reflection::Planar { resolution_scale, max_distance, clip_plane_bias };
// New: the v0.9.1 look
let reflection = Reflection::Planar {
    resolution_scale,
    max_distance,
    clip_plane_bias,
    reduced_quality: false,
    roughness_blur: 0.0,
};

// Old
match operator {
    TonemapOperator::AgX => "AgX",
    TonemapOperator::AcesFitted => "ACES",
    TonemapOperator::Neutral => "Neutral",
}
// New
match operator {
    TonemapOperator::AgX => "AgX",
    TonemapOperator::AcesFitted => "ACES",
    TonemapOperator::Neutral => "Neutral",
    _ => "Other",
}
```

`build_brdf_lut` returns a `BrdfLut` (it was an `IblImage`), and `IblMaps::brdf` has the same type:

```rust,ignore
let lut = build_brdf_lut();
let texel: [f32; 4] = lut.texel(x, y);
let bytes = lut.rgba16f(); // upload as wgpu::TextureFormat::Rgba16Float
```

`hwrt::GpuAccelMesh` gained `geometries`, for a mesh with several index ranges. Pass an empty slice for one range:

```rust,ignore
let mesh = GpuAccelMesh {
    key, vertex_buffer, first_vertex, vertex_stride, index_buffer, first_index, opaque,
    geometries: &[],
};
```

Cameras carry their up vector, so a camera's roll is drawn (ADR-17485). `ExtractedCamera`, `LayerCamera` and `LightView`
gained `up`, and `main_view_projection` takes `up` after `target`. Pass `Vec3::Y` for a level camera.

`MeshPaint` gained `format_version`, and `MeshPaintPart` the bounds and vertex samples of its mesh (ADR-16676). Both
have a `Default` to spread; `MeshPaint impl Default` now fills in the version. Both hold floats, so `MeshPaint impl Eq`
and `MeshPaintPart impl Eq` are gone: compare with `==` and do not use them where `Eq` is required.

`TerrainBudget` gained `vt_block_compress`, which is off by default (ADR-16665): spread.
`MeshPaint` gained `format_version`, and `MeshPaintPart` gained `bounds_min`, `bounds_max` and `samples` (ADR-16676).
Build them with `MeshPaint::new`, `MeshPaintPart::painted` or `MeshPaintPart::filled`. `MeshPaint impl Default` writes
version 1. `MeshPaint impl Eq` and `MeshPaintPart impl Eq` are gone; both types still implement `PartialEq`.

`FORWARD_EXTRA_BLOCKS` has 8 entries (was 7). Use its `len()` or a slice instead of a fixed array length.

Systems with new parameters: `extract_frame`, `extract_render_overrides`, `render_planar_reflections`,
`render_texture_views` and `foliage_dynamics::system::update_foliage_dynamics`. `debug_view::apply_debug_view` takes
`DebugViewInputs` in place of `Res<DebugView>`.

`cooked_model::CookedModelError` gained `TooManyJoints`, and `cooked_model::CookedModelLodsError` gained `TooManyJoints`
and `Morphs`: add arms, or print the error.
`RenderError` gained `StartupRefused`, for a window device that no start-up rung could create. An exhaustive `match`
needs an arm for it.

MetalFX is a third vendor upscaler (ADR-16909). `VendorUpscaler::ALL` has 3 entries (was 2) and `UpscalerKind::ALL` has
one more: use `len()` instead of a fixed array length. `upscaler::plugin::VendorRuntimes` and
`upscaler::plugin::probes` cover it as well.

`resolution_policy::ResolutionInputs` gained `apple_mac` (ADR-16858): `false` is the old behavior.
`sync_resolution_policy` has a new parameter. Only code that calls the system directly changes.

`WaterBodySubmersion` gains `sediment`, the extra optical load of shallow water at the camera. Set it to `0.0` for the
earlier look.

### regia_net

New fields:

| Item | New fields | Change |
|---|---|---|
| `ServerConfig` | `abuse`, `compatible_builds`, `flush_budget`, `payload_compression` | Spread |
| `ClientConfig` | `restamp_after_clock_step` | Spread (`false` keeps the v0.9.1 rule: each due tick comes once) |
| `LinkOptions` | `io_pump_interval_ms` | Spread |
| `InputTiming` | `ticks_redelivered` | Spread (it counts the input ticks that came due a second time) |
| `PredictionSettings` | `input_delay`, `tiered` | Spread (the default adds no delay) |
| `session::SessionSettings` | `predict_on_rules_mismatch`, `rules_transfer_max_bytes` | Spread |
| `relay::RelayConfig` | `max_lobbies_per_ip`, `source_requests_per_second`, `source_request_burst`, `flow_bytes_per_second` | Spread |
| `predict::PredictionEvents` | `status_changed` | Spread |
| `HitFilter` | `bits`, `rewound_predicate` | Spread |
| `external_replication::ExternalConfig` | `budget_order` | Spread (`ExternalBudgetOrder::Priority` is the v0.9.1 order) |
| `lobby::hub::HubClientConfig` | `limits` | Spread |
| `lobby::hub::HubSettings` | `owner_timeout_ms` | Spread |
| `server_host::ServerSettings` | `port_mapping` | Spread |
| `handoff::HandoffSuccessorRow` | `route` | Spread |
| `handoff::PromotionPlan`, `handoff::ResumeTarget`, `handoff::RosterEntry` | `route` | No `Default`: name the field, as below |
| `lagcomp::HistoryTick`, `lagcomp::HitReport`, `LagHit` | `bits` | No `Default`: `bits: 0` |
| `lagcomp::QueryRecord` | `bits_mask`, `bits_equals`, `bits_filtered` | No `Default`: `None`, `None`, `0` |
| `NetStatus` | `refusal`, `local_seat`, `tables`, `flush_budget`, `payload_compression` | No `Default`: `None` for all five |
| `PeerRow` | `compression`, `seat_health` | No `Default`: name the fields |
| `replication::GatheredConn` | `removal_runs` | No `Default`: name the field |
| `lockstep::LockstepConfig` | `frame_budget_seats` | Spread (64 seats; set it to the most seats a match can have) |

```rust,ignore
// Old
let target = ResumeTarget { addr, /* ... */ };
// New: a direct connection, as before
let target = ResumeTarget { addr, /* ... */ route: SuccessorRoute::Direct(addr) };
```

Counters and status that you read gained fields: `LinkStats` (`pacing`, `paced_bytes`, `pacing_delay_ms`,
`ack_interval_ms`, `ack_interval_max_ms`, `credit_limited_ms`), `predict::PredictionStats` (`resim_ticks_max`,
`resim_capped` and the `tiered_` counts), `interp::InterpCounters` (`extrapolation_ms`),
`PlayFeelMetrics` (`interp_dilated_frames`, `interp_hitches_detected`), `play_feel::SoakReport` (`dilated_frames`,
`hitches_detected`),
`relay::RelayStatus` (`reclaimed`, `send_dropped`),
`status::EndpointTotals` (`abuse_strikes`, `abuse_bans`), `replication::StateCounters` (removal and spawn-template
counts), `replication::ClientStateCounters` (`template_spawns`), `external_replication::ExternalClientCounters`
(`defer_sent`, `hidden`, `charged_bytes`, `charge_clamped_bytes`, `multi_sends`, `merged_baselines`),
`external_replication::ExternalClientStats` (`join`, `seat_health`), `external_replication::ExternalStats` (`join_wave`)
and `external_replication::InterpolatorCounters` (`stale`, `resets`). `interp::InterpCounters` now holds a float, so it
no longer implements `Eq` (`interp::InterpCounters impl Eq`): compare it with `==` or by field.

`lockstep::LockstepStatus`, which you also read, gained `frame_bytes`, `frame_budget_bytes` and
`frame_budget_refusals`.

New variants. Add an arm for each one, or a `_` arm:

| Item | New variants |
|---|---|
| `ServerEvent` | `AbuseBanned { addr, block, reason, ban_s }` |
| `session::SessionMsg` | `RulesBegin`, `RulesChunk`, `RulesAck`, `PresentationReady { travel_id }` |
| `session::ClientSessionEvent` | `RulesReceived`, `RulesApplied`, `RulesMismatch` |
| `session::ServerSessionEvent` | `PeerRulesAck`, `RulesActivated` |
| `handoff::HandoffError` | `BadRoute`, `RouteIdentity`, `RoutePending` |
| `external_replication::ExternalError` | `StaleStream { seq }` |
| `migration::JournalError` | `AckPastNewest { tick, newest }` |
| `host_check::Reachability` | `ReachableSameIp` |
| `lobby::hub::HubNotice` | `Operator(Option<String>)` |
| `lockstep::LockstepError` | `FrameBudget { needed, budget }` |

```rust,ignore
match event {
    ServerEvent::AbuseBanned { addr, ban_s, .. } => log::warn!("{addr} banned for {ban_s} s"),
    // the arms you already have
}
```

`interp::StepApply` is a plain function pointer that also receives the tick. Only code that names the type changes:

```rust,ignore
// Old
let apply: StepApply = Box::new(move |world, entity| install(world, entity));
// New: a function that captures nothing
fn install_at(world: &mut World, entity: Entity, tick: u64) { /* ... */ }
let apply: StepApply = install_at;
```

`codec::LayoutHasher impl Default` is now derived. Existing calls to `default()` work unchanged.

`server_host::CliOverrides` gained `agent_port`, the port of `--agent=PORT` (ADR-16022): spread.

### regia_terrain

Water queries take the wake field as a last argument, so that a query can include boat wakes:

```rust,ignore
// Old
let hit = water.surface(x, z);
let ray = water.raycast(origin, direction, max_distance);
// New: the v0.9.1 answer
let hit = water.surface(x, z, None);
let ray = water.raycast(origin, direction, max_distance, None);
// New: include wakes, with `wakes: Res<WakeField>` in your system
let hit = water.surface(x, z, Some(&wakes));
```

This applies to `water_body::WaterQuery::surface`, `water_body::WaterQuery::raycast`, `water_body::surface_at` and
`water_body::raycast_all`.

New fields:

| Item | New fields | Change |
|---|---|---|
| `WaterSettings` | `shore_refraction`, `wake` | Spread |
| `WaterLook` | `glitter` | Spread, or `..WaterLook::ocean()` |
| `FftOcean` | `foam_look`, `tile_blend` | Spread |
| `LayerDesc` | `aspect`, `curvature` | No `Default`: `..LayerDesc::ground()` |
| `ImpostorProto` | `remap_delta`, `remap_axis` | Spread (112 bytes, was 80) |
| `ScatterFrameStats` | `impostor`, `culled`, `color_triangles`, `visible_triangles` | You read it; nothing to change |
| `water_body::ShoreBakeDesc`, `water_body::WaterShore` | `period` | No `Default`: name the wave period in seconds |
| `water_body::ShoreField` | `travel_time`, `travel_dir` | Use `ShoreField::bake_terrain` |
| `SwashSettings` | `bed`, `bed_revision` | Spread |
| `source::RasterDescriptor` | `missing_data` | No `Default`: `..RasterDescriptor::legacy(...)`, or `MissingDataPolicy::Refuse` |
| `LevelGround`, `LevelTerrainLoad`, `LevelTerrainSource` | `source_spacing_z_m`, `source_valid_mask` | No `Default`. The engine builds them; code that builds one sets both to `None` |
| `gpu::vt::VtLayout` | `half_depth` | No `Default`. Use the value of `half_width` for a square terrain |
| `ScatterView` | `extra_light_dirs` | No `Default`: `[None; regia_render::MAX_EXTRA_DIRECTIONAL]` |
| `GrassRequest` | `far_tint`, `grounding` | Spread; `None` follows the tier and the render profile |
| `GrassBudget` | `far_tint` | Start from `GrassQuality::budget()`; `false` is the old look |
| `GrassReport` | `far_tint`, `far_tint_supported`, `grounding` | You read it; nothing to change |

`SwashError` gained the variant `BedGridSize`: a `match` without `_` needs a new arm.

Shore baking and the swell functions, for code that works below the water plugin:

| Item | Change |
|---|---|
| `water_body::ShoreField::bake_terrain` | New last argument `period: f32`, the wave period in seconds |
| `water_body::swell::SwellInstant::sample_on` | New last argument `Option<ShoreRefraction>`; `None` is the v0.9.1 result |
| `water_body::swell::SwellInstant::grid_offset_local_on` | The same new last argument |
| `water_body::swell::SwellInstant::rest_point_on` | New last argument, a closure that returns `Option<ShoreRefraction>`; pass `\|_\| None` |
| `water_body::gpu::ring_vertex_snapped` | New last argument `refraction: bool`; `false` is the v0.9.1 result |
| `water_body::gpu::ring_vertex_ocean` | Its arguments moved into `RingOceanParams` |
| `gpu::shader_sources` | Returns 10 entries (was 5). Iterate instead of indexing |

```rust,ignore
// Old
let vertex = ring_vertex_ocean(&body, shore, &maps, (&grid, center), seconds, cap, local);
// New
let vertex = ring_vertex_ocean(
    &body,
    RingOceanParams { shore, maps: &maps, ring: (&grid, center), seconds, cap, local, refraction: false },
);
```

`water_body::float::SEA_WATER_DENSITY` is now defined in `water_body`. The old path still works.

`VirtualTextureSettings` gained `block_compress`, and `VtStats` gained `encode_ms` and `block_compress` (ADR-16665).
Spread both.

`DeformOp`, `DeformOpMm` and `DeformTxError` were added and changed after v0.9.1. A v0.9.1 project cannot use them, so
there is nothing to change.
`DeformOp`, `DeformOpMm`, `DeformTxError` and `SandParamError` were added and changed after v0.9.1. A v0.9.1 project
cannot use them, so there is nothing to change.

The swash strip reads its bed from a source you choose: `SwashSettings` has the new fields `bed` and `bed_revision`
(spread `..SwashSettings::default()`; the default source is the terrain, as before).

Systems with new parameters: `extract_runtime_scatter`, `grass::trample_run::update_grass_trample` and
`water_body::plugin::sync_water`.

`water_body::WaterVertex` gained `grade`, the slope of a river ribbon along its flow (ADR-17421). A mesh you build yourself
sets it to `0.0` for a flat surface.

The impostor check also takes exported plants (ADR-16896). In `scatter::impostor_check::BakedTree` and
`scatter::impostor_check::TreeCheck`, `tree` is an `Option`: it is `None` for a plant.
`scatter::impostor_check::ShadeTri` has a color, a texture coordinate and a tangent for each corner, and `surface`.

`water_body::SwashDrawUniform` gains `owned`, the world area `[min_x, min_z, max_x, max_z]` that another surface draws. Zeros
mean no area, as before.

`water_body::WaterDebug` gains the views `Depth`, `Velocity` and `Owner`, and `water_body::WaterDebug::ALL` lists them. Add
the three arms to an exhaustive `match`.

`water_body::plugin::sync_water_body_submersion` also reads `OriginOffset` and `ShallowWaterState`. The plugin adds the
system, so only code that schedules it changes.

### regia_script_lua

The parts that connect Lua to the ECS are behind the new Cargo feature `ecs`. It is on by default, so most projects
change nothing. If you use `default-features = false`, add it and a Lua version:

```toml
regia_script_lua = { workspace = true, default-features = false }                      # old
regia_script_lua = { workspace = true, default-features = false, features = ["ecs", "lua51"] }  # new
```

The Lua version is a Cargo feature too (ADR-15578). `lua51` is on by default and is what v0.9.1 used; `luau` builds Luau
instead. With `default-features = false`, name exactly one of them, or the build stops.

Leave `ecs` out for a Lua host that has no ECS world. The feature covers:

- `EcsModWorld`, `EcsModWorld impl ModWorld`, `EcsModWorld impl ModWorldView`, `EcsModWorld::new` and
  `EcsModWorld::take_component_visits`.
- `LuaModsPlugin`, `LuaModsPlugin impl Clone`, `LuaModsPlugin impl Plugin`, `LuaModsPlugin::new`,
  `LuaModsPlugin::with_authority`, `LuaModsPlugin::with_host_commands`, `LuaModsPlugin::with_limits`,
  `LuaModsPlugin::with_parallel_ticks`, `LuaModsPlugin::with_seed`, `LuaModsPlugin::with_tick_workers` and
  `LuaModsPlugin::with_watch`.
- `LuaSpawned`, `LuaSpawned impl Clone`, `LuaSpawned impl Component`, `LuaSpawned impl Debug`, `LuaSpawned impl Eq` and
  `LuaSpawned impl PartialEq`.
- `LuaComponent impl Component`, `LuaComponent impl Reflect`, `LuaMods impl Resource` and `LuaValue impl Reflect`.
- `ModFiles::from_mods_vfs`, `fuzz` and `fuzz::fuzz_targets`.

`EcsModWorld impl ModWorldView`, `LuaModsPlugin::with_parallel_ticks` and `LuaModsPlugin::with_tick_workers` are newer
than v0.9.1.

`LuaModManifest` gained `parallel_tick: bool` and has no `Default`. If you build a manifest in code, set it to `false`
for the v0.9.1 behavior.

`LuaErrorCode` gained `Dialect`: the chunk names a Lua version this build does not run. A `match` without `_` needs a
new arm, and `LuaErrorCode::ALL` has 15 entries instead of 14.

### regia_app

`ScheduleExecutor` gained `DeterministicParallel`, which is now the default on desktop (section 6). A `match` on it
needs an arm:

```rust,ignore
match executor {
    ScheduleExecutor::SingleThreaded => "single",
    ScheduleExecutor::MultiThreaded => "multi",
    ScheduleExecutor::DeterministicParallel => "deterministic parallel",
}
```

These items were added and removed again after v0.9.1. A v0.9.1 project cannot use them, so there is nothing to change.
Choose the executor with `ScheduleExecutorSetting`.

- `det_parallel`
- `det_parallel::DetMode`, `det_parallel::DetMode::as_str`, `det_parallel::DetMode impl Clone`,
  `det_parallel::DetMode impl Copy`, `det_parallel::DetMode impl Debug`, `det_parallel::DetMode impl Default`,
  `det_parallel::DetMode impl Eq`, `det_parallel::DetMode impl PartialEq`
- `det_parallel::DetPlanPass`, `det_parallel::DetPlanPass impl Debug`,
  `det_parallel::DetPlanPass impl ScheduleBuildPass`
- `det_parallel::DetStatus`, `det_parallel::DetStatus impl Clone`, `det_parallel::DetStatus impl Copy`,
  `det_parallel::DetStatus impl Debug`, `det_parallel::DetStatus impl Default`, `det_parallel::DetStatus impl Eq`,
  `det_parallel::DetStatus impl PartialEq`
- `det_parallel::DeterministicParallelExecutor`,
  `det_parallel::DeterministicParallelExecutor impl SystemExecutor`

`UpdateAnchor`, `PostAnchor` and `DetRejection` were added and changed after v0.9.1. A v0.9.1 project cannot use them,
so there is nothing to change.

### regia_vfx

| Item | What is new | Change |
|---|---|---|
| `format::RenderModule` | `texture`, `uv_rects`, `material`, `graph` | Spread |
| `format::UpdateModule` | `ground_follow` | Spread |
| `format::BlendMode` | Variant `Premultiplied` | Add an arm |
| `format::ShapeDef` | Variant `Ring { radius }` | Add an arm |
| `mesh_shape::VfxMeshError` | Variant `BadAttribute { attribute, count, vertices }` | Add an arm |
| `PrecipitationKind` | Variants `Dust`, `Ash`, `Custom(VfxHandle)` | Add an arm |
| `PrecipitationRates` | `particulate`, `particulate_look` | `..PrecipitationRates::NONE` |
| `WeatherConfig` | `particulates` | Spread |
| `PrecipCounts` | `particulate` | Spread |
| `PrecipFrame` | `particulate_offset_m` | No `Default`: `0.0` |
| `PrecipitationReport` | `particulates_drawn` | You read it; nothing to change |
| `EmitterGpu` | `art: [u32; 4]` (288 bytes, was 272) | No `Default`: name the field, and update a shader that declares the struct |
| `sim::SpawnJob` | `initial_age` | No `Default`: `0.0` starts at spawn time |
| `gpu::SpawnJobGpu` | `age_pad: [f32; 4]` | No `Default`: name the field, and update a shader that declares the struct |
| `VfxCamera` | `up` (ADR-17485) | No `Default`: `Vec3::Y` is a level camera, or use `VfxCamera::looking_at` |
| `scene::VfxSceneSizes` | `death_nodes_capacity` | Spread |

The system `crash::publish_blast_gusts` skips the crash sequences of a parked layer. The engine's plugin adds it, so only
code that calls it directly changes.

```rust,ignore
// Old
let rates = PrecipitationRates {
    rain_mm_per_h, snow_fraction, snow_we_mm_per_h, snow_depth_mm_per_h, drop_lambda_per_mm, visibility_m,
};
// New
let rates = PrecipitationRates {
    rain_mm_per_h, snow_fraction, snow_we_mm_per_h, snow_depth_mm_per_h, drop_lambda_per_mm, visibility_m,
    ..PrecipitationRates::NONE
};
```

A blast's front slows down as it travels (ADR-17526), so its arrival depends on the size of the blast. These functions
take the `CrashScale` first: `crash::blast_arrival_seconds`, `crash::blast_arrival_step`, `crash::blast_arrival_time`,
`crash::blast_front_radius` and `crash::blast_front_reached`.

```rust,ignore
// Old
let at = blast_arrival_time(origin, listener);
// New
let at = blast_arrival_time(scale, origin, listener);
```

`ShockFrontRingSpec` gained `charge_kg`: `0.0` keeps the constant speed. `crash::SURFACE_BURST_FACTOR` is now
`regia_core::blast_front::SURFACE_BURST_FACTOR` under its old name, so there is nothing to change.

Systems with new parameters: `crash::drive_crash_sequences` and `impact_fx::drive_shock_front_rings` (ADR-17543).

### regia_input

`InputSource` gained `MouseWheel { axis, direction }` and `MouseWheelAxis(WheelAxis)`. A `match` needs both arms:

```rust,ignore
match source {
    InputSource::MouseWheel { axis, direction } => wheel_label(axis, direction),
    InputSource::MouseWheelAxis(axis) => wheel_axis_label(axis),
    // the arms you already have
}
```

`Pad` gained `info` (the device's name and ids). Use a spread if you build one in a test.

Systems with new parameters: `evaluate_actions`, `evaluate_actions_unless_stepped` and `poll_android_gamepads`.

`GamepadBackendState` gained `Evdev`, `EvdevUnavailable` and `EvdevCarried` for FreeBSD (ADR-16823): add the arms.

`PadReader`, `PadReader impl Debug`, `PadReader impl Default`, `PadReader::available`, `PadReader::new` and
`PadReader::read` also exist on FreeBSD now (ADR-15360). On the other platforms there is nothing to change.

### regia_platform

| Item | What is new | Change |
|---|---|---|
| `GamepadAxis` | Variant `Raw(u32)`, for joysticks and wheels | Add an arm |
| `GamepadButton` | Variant `Raw(u32)` | Add an arm |
| `Window` | `cursor_image` | Spread |
| `CleanExitSettings` | `skip_gpu_teardown` | Spread |
| `CursorCalls` | `image_creates`, `image_calls`, `last_image_custom` | Spread |

```rust,ignore
match button {
    GamepadButton::Raw(index) => format!("Button {index}"),
    // the arms you already have
}
```

`WaylandPhysicalKeyboard`, `WaylandPhysicalKeyboard impl Drop`, `WaylandPhysicalKeyboard::connect`,
`WaylandPhysicalKeyboard::key` and `native_crash::is_attached` exist on the same platforms as before. Only the way the
platform condition is written changed, so there is nothing to change.

### regia_physics

| Item | What is new | Change |
|---|---|---|
| `PhysicsSettings` | `execution` | Spread |
| `PhysicsStats` | `step_times`, `articulations`, `articulation_links`, `articulation_rows` | You read it; spread in a test |
| `aero::AircraftConfig` | `effects`, `shell` | Spread |
| `aero::EngineConfig` | `propeller` | Spread |
| `debug_draw::PhysicsDebugKinds` | `aero` | Spread from `PhysicsDebugKinds::ALL` or `NONE` |
| `prediction::PredictionFacadeError` | Variants `UnsupportedShape`, `SnapshotFailed(String)`, `Predict(PredictError)` | Add arms or `_` |
| `JointKind` | Variants `Gear`, `RackAndPinion`, `Pulley`, `Path` (ADR-16716) | Add arms or `_` |
| `cloth::ClothError` | Variants `Backend { reason }`, `NoSeams` | Add arms or `_` |
| `cloth::GarmentError` | Variant `BindNoSkeleton { reason }` | Add an arm or `_` |
| `cloth::garment::GarmentLayerSource` | `attach_slack`, `attach_damping`, `joint_pins` | No `Default`: `0.0`, `0.0` and `Vec::new()` keep the old behavior. Files without the fields still load |

```rust,ignore
// The default is Strict: one thread, the same result on every platform.
let settings = PhysicsSettings {
    execution: PhysicsExecution { mode: PhysicsMode::Fast, ..Default::default() },
    ..Default::default()
};
```

Use `Fast` only where every peer runs the same binary, never for lockstep between platforms.

`aero::AeroError` gained `Shell(ShellError)` and `UnknownShape { name }`: a `match` without `_` needs new arms. An
aircraft that sets none of the new fields flies as before.

Systems with new parameters: `step_physics`, `aero::drive_aircraft`, `debug_draw::collect_physics_debug`,
`physics2d::step_physics_2d`, `physics2d::sync_2d_inputs` and `physics2d::sync_2d_parked`.

The 2D world has its own handle types, so your code no longer names a type of the physics library:

| Item | Change |
|---|---|
| `physics2d::Body2dHandle`, `physics2d::Collider2dHandle` | They wrap a `RawBody2dHandle` and a `RawCollider2dHandle` |
| `physics2d::PhysicsWorld2d::entity_of_collider` | Takes a `RawCollider2dHandle`: pass `handle.0` |
| `physics2d::PhysicsWorld2d.world` | A `World2dView` with `bodies`, `colliders`, `integration_parameters` and `gravity` |
| `physics2d::ColliderShape2d` | New `ConcavePolygon { points }` and `PlanarOutline { chains }`: add arms |

#### Handles and queries

Follow [the typed API migration guide](../../book/manual/physics-typed-api-migration.md) for before and
after examples. Keep both the index and generation when storing a handle. A slot can be reused.

| Previous API | Migration |
|---|---|
| `BodyMarker`, `RigidBodyHandle`, `RigidBodyHandle impl Clone`, `RigidBodyHandle impl Component`, `RigidBodyHandle impl Copy`, `RigidBodyHandle impl Debug` | Use `BodyHandle`. The aliases share its implementations. |
| `RigidBodyHandle::from_raw`, `ColliderHandle::from_raw`, `JointHandle::from_raw` | Rebuild from the pair with `from_raw_parts`. |
| `RigidBodyHandle::from_rapier`, `RigidBodyHandle::to_handle`, `ColliderHandle::from_rapier`, `ColliderHandle::to_handle`, `JointHandle::from_rapier`, `JointHandle::to_handle` | Pass typed handles directly, including to `PhysicsWorld::entity_of_body` and `PhysicsWorld::remove_body`. |
| `Gravity`, `convert`, `convert::from_rapier_pose`, `convert::from_rapier_rotation`, `convert::from_rapier_vec3`, `convert::to_rapier_angvec`, `convert::to_rapier_pose`, `convert::to_rapier_rotation`, `convert::to_rapier_vec3` | Use engine vectors and rotations. Construct gravity with `Gravity::new`. |
| `CombineRule::to_rapier`, `LockedAxes::to_rapier`, `shape_to_shared_shape`, `step::shape_to_shared_shape` | Supply the combine rule, locks and shape directly in the engine descriptors. |
| `PhysicsLayers::interaction_groups`, `PhysicsLayers::query_groups` | Read the two `u32` masks on `LayerGroups`. |
| `RaycastHit`, `RaycastHit impl Clone`, `RaycastHit impl Copy`, `RaycastHit impl Debug`, `RaycastHit impl PartialEq` | The alias and its trait implementations resolve to `RayHit`. |
| `ShapeCastHitInfo`, `ShapeCastHitInfo impl Clone`, `ShapeCastHitInfo impl Copy`, `ShapeCastHitInfo impl Debug`, `ShapeCastHitInfo impl PartialEq` | Use `ShapeHit` for shape casts. |
| `PhysicsQuery::raycast`, `PhysicsQuery::raycast_all`, `PhysicsQuery::raycast_batch`, `WorldQueries::raycast`, `WorldQueries::raycast_all`, `WorldQueries::raycast_batch`, `OrderedRayBatch::hits` | Update explicit return types to use `RayHit`. |
| `PhysicsQuery::shapecast`, `PhysicsQuery::shapecast_batch`, `WorldQueries::shapecast`, `WorldQueries::shapecast_batch` | Update explicit return types to use `ShapeHit`. |

#### World access

Remove imports from `tracked_sets`. Choose an operation on `PhysicsWorld` according to the data you need.

| Previous access | Replacement |
|---|---|
| `PhysicsWorld.bodies`, `tracked_sets::TrackedBodySet`, `TrackedBodySet`, `TrackedBodySet::new`, `TrackedBodySet impl Default`, `TrackedBodySet impl Deref`, `TrackedBodySet impl Index` | Get handles with `body_handles` and read each `body_snapshot`. |
| `TrackedBodySet::insert`, `TrackedBodySet::remove`, `TrackedBodySet::get_mut`, `TrackedBodySet::get_pair_mut`, `TrackedBodySet::get_unknown_gen_mut`, `TrackedBodySet::iter_mut`, `TrackedBodySet impl DerefMut`, `TrackedBodySet impl IndexMut` | Use `spawn_body`, `remove_body` and the body setters with a live handle. |
| `PhysicsWorld.colliders`, `tracked_sets::TrackedColliderSet`, `TrackedColliderSet`, `TrackedColliderSet::new`, `TrackedColliderSet impl Default`, `TrackedColliderSet impl Deref`, `TrackedColliderSet impl Index` | Iterate `collider_handles` and inspect `collider_snapshot`. |
| `TrackedColliderSet::insert`, `TrackedColliderSet::insert_with_parent`, `TrackedColliderSet::remove`, `TrackedColliderSet::set_parent` | Pass a parent when calling `spawn_collider`. Keep the new handle if you remove and recreate a collider. |
| `TrackedColliderSet::get_mut`, `TrackedColliderSet::get_pair_mut`, `TrackedColliderSet::get_unknown_gen_mut`, `TrackedColliderSet::iter_enabled_mut`, `TrackedColliderSet::iter_mut`, `TrackedColliderSet impl DerefMut`, `TrackedColliderSet impl IndexMut` | Apply individual changes through the collider setters. |
| `PhysicsWorld.islands`, `tracked_sets::TrackedIslandManager`, `TrackedIslandManager`, `TrackedIslandManager::new`, `TrackedIslandManager impl Clone`, `TrackedIslandManager impl Default`, `TrackedIslandManager impl Deref`, `TrackedIslandManager impl DerefMut`, `TrackedIslandManager::active_bodies`, `TrackedIslandManager::num_active_bodies`, `TrackedIslandManager::wake_up` | Call `active_body_handles`, `active_body_count` or `wake_body`. |
| `PhysicsWorld.broad_phase`, `tracked_sets::TrackedBroadPhase`, `TrackedBroadPhase`, `TrackedBroadPhase::new`, `TrackedBroadPhase impl Clone`, `TrackedBroadPhase impl Default`, `TrackedBroadPhase impl Deref`, `TrackedBroadPhase impl DerefMut`, `PhysicsWorld::query_pipeline`, `PhysicsWorld::query_pipeline_mut` | Run spatial queries through `WorldQueries`. |
| `PhysicsWorld.impulse_joints`, `PhysicsWorld.multibody_joints` | Use `create_joint` or `create_multibody_joint`. |
| `PhysicsWorld.narrow_phase`, `PhysicsWorld::set_contact_filter`, `PhysicsWorld::set_pre_solve` | Read `contact_pairs` and use engine types in callbacks. |
| `PhysicsWorld.ccd_solver`, `PhysicsWorld.pipeline`, `PhysicsWorld.soft_bodies` | Let the world manage solver state and call `step_simulation` for a manual step. |

#### Gameplay and systems

- Pass body handles through `aero::Aircraft::chassis`, `hover::HoverCraft::chassis`, `vehicle::Vehicle::attach`,
  `vehicle::Vehicle::chassis`, `vehicle_trailer::Trailer::chassis`, `vehicle_trailer::Trailer::couple`,
  `vehicle_trailer::Trailer::hitch_distance`, `vehicle_trailer::Trailer::spawn_coupled` and `vehicle_trailer::Trailer::tow`.
  Read the ground collider on `vehicle::WheelState` as an optional collider handle. The wheels in
  `vehicle_snapshot::VehicleSnapshot` are `WheelSnapshot` records.
- Use the same body handle for `move_character`, `character::move_anchored_character`, `capsule_has_headroom`,
  `destruction::ActiveChunk`, `destruction::ActiveSection.body`, `destruction::DestructionPhysics::intact_body`
  and `destruction::add_fixed_box`. Handle unsupported shapes and failed checkpoints when matching
  `prediction::PredictionFacadeError`.
- In `character::move_character_unpushed`, pass the character's own body as `Option<BodyHandle>`.
  Pass props that receive a separate network impulse as `&[BodyHandle]`. They still block the
  character on both the movement sweep and the ground carry. Keep the generation with each slot
  so a replacement prop can receive its own push.
- Update explicit system signatures for `apply_force_fields`, `despawn_expired_debris`, `enforce_body_budget`,
  `init_debris_spawn_times`, `step::sync_collider_changes`, `sync_added_colliders`, `sync_body_properties`,
  `sync_joints`, `sync_kinematic_poses`, `sync_removed` and `sync_velocity_and_forces`. Registering a system by
  name lets the scheduler infer the parameters.
- A removed sensor raises `TriggerExit` only while at least one collider in the world asks for collision events. Set
  `active_events.collision` on the sensor or on the collider it senses. `PhysicsWorld::intersection_pairs` still reads
  the overlaps of every sensor.
- In 2D, `physics2d::step_physics_2d`, `physics2d::sync_2d_inputs` and `physics2d::sync_2d_parked` use the wrapped handles
  described above. Only direct calls change.

`authored_collision::attach_authored_colliders` reads `RigidBody` and `ChildOf`, and `physics2d::sync_2d_tilemaps` visits
every tile map that is not parked. The plugins add both systems, so only code that schedules them changes.

### regia_framework

`character::RapierCharacterQuery` is now an alias of `character::PhysicsCharacterQuery`. Code that names the old type
still compiles with a warning. The trait implementation (`character::RapierCharacterQuery impl CollisionQuery`) belongs
to the new type.

`physics_audio::refresh_physics_footstep_surfaces` and `physics_wind::apply_wind_drag` query `BodyHandle`. Only code
that calls these systems directly changes.

`season::SeasonLook` gained `remap`. It has no `Default`:

```rust,ignore
let look = SeasonLook { leaf_fall: 0.4, ..SeasonLook::NEUTRAL };
```

A type that implements `script::ReflectScript` by hand must now also implement `Script` and `PartialReflect`, for
example with `#[derive(Reflect)]` (ADR-15877). `#[derive(Script)]` needs no change.

`camera::sensor::ShakeKind` and `camera::sensor::ShakePreset` gained `ShockWave`: add an arm.
`extension::ExtensionManifest` gained `editor_tools` and has no `Default`: use an empty list.
`physics_audio::PairVoice`, which the engine fills in, gained `asset_entities` and `selection` (ADR-15953).

Systems with new parameters: `camera::ortho::write_view2d` and `physics_audio::physics_audio_step`.

`buoyancy::apply_buoyancy` has new parameters for the wake field and the water settings. `buoyancy::apply_hull_buoyancy`
is a new system that changed after v0.9.1, so there is nothing to change. The framework's plugin adds both.

`net_body::ReplicatedBody` gained `predict`: spread. Two results that you read gained fields: `net_body::NetBodyReport`
(`predicted`, `refused`, `prediction_policy`, `prediction_stats`) and `net_body::NetBodyRow` (`ticks_in_set`,
`last_correction_m`, `refused_reason`).

`settings::AccessibilitySettings` gained `follow_os` (on by default). A struct literal needs
`..AccessibilitySettings::default()`; settings files without the field still load.
`meshlet_bridge::ForwardReason` gained `Weathering`: a `match` over it needs the new arm.
`meshlet_bridge::ForwardReason::ALL` has 9 entries (was 8).

The camera and ground effects of a blast can follow its slowing front (ADR-17526).
`camera::shock_wave::ShockWaveProfile` and `shock_shake::ShockShake` gained `charge_kg`: `0.0` keeps the old constant
speed. `ground_shock::GroundShock::default` now has an `air_speed_m_s` of 0, which follows the front of `yield_kt`. Set
it to `ground_shock::AIR_SPEED_M_S` for the old constant speed.

### regia_audio

`AudioSettings` gained `output_sample_rate` and `world_seed`: spread. `StealPolicy` gained `Random`: add an arm.

```rust,ignore
let settings = AudioSettings { voice_limit: Some(64), ..Default::default() };
```

`ambience_bed_sync` takes `Option<ResMut<AmbienceBed>>`. Only code that calls the system directly changes.

`AudioListenerFollow` gained `ExteriorCamera`: add an arm. `audio_propagation_sync` has a new parameter for the camera
view.

Patches can be attached to an entity, and a parameter can follow the rate of change of another one (ADR-15952):

| Item | What is new | Change |
|---|---|---|
| `PatchParamDef` | `derivative` | Spread, or `None` for the v0.9.1 behavior |
| `PatchInfo` | `entity`, `hearing` | You read it, so there is nothing to change |
| `PatchLayerInfo` | `fired_this_tick` | You read it, so there is nothing to change |
| `PatchParamInfo` | `derivative` | You read it, so there is nothing to change |

`AudioPatch::from_def` and `AudioPatch::from_def_with_loopgen` take the sound resolver as `FnMut`. A closure that
worked in v0.9.1 still works.

`ImpactSource` gained `Asset(ImpactAssetRole)`, for a sound set that a prefab or an entity names (ADR-15953): add an
arm. `ImpactPlay`, which you read, gained `set`. `audio_sync` has a new parameter for the 2D listener.

Vehicle audio has new fields and variants (ADR-17355):

| Type | New | What to do |
|---|---|---|
| `VehicleAudioDef` | `boost`, `turbo`, `lift`, `crackle`, `blow_off`, `rate_triggers` | Spread `..VehicleAudioDef::placeholder()`, or name the new fields |
| `VehicleAudioInputs`, `VehicleAudioParams` | `boost` | Spread |
| `VehicleVoiceRole` | variant `Turbo` | A `match` without `_` needs a new arm |
| `VehicleOneShotKind` | variants `Crackle`, `BlowOff`, `Rate` | A `match` without `_` needs new arms |

`LoopGenCache impl Default` is written by hand now. Calls to `default()` work unchanged.

### regia_animation

`SpringChain` gained `joint_limits`, `tuning`, `stretch` and `root_travel`: spread. `motion_matching::EntrySource`
gained `custom_features` and has no `Default`:

```rust,ignore
let chain = SpringChain { enabled: true, ..Default::default() };
// EntrySource: keep the fields you set, and add
custom_features: Vec::new(),
```

`authoring::EditCurve` and `authoring::EditPropertyTrack` gained `handles`, the authored tangent handles (ADR-15570):
spread. `motion_matching::MotionQuery` gained `custom_features`: spread. `motion_matching::FeatureSchema` gained
`custom_channels` and has no `Default`: `FeatureSchema::new(root_joint, feet)` leaves it empty, as in v0.9.1.
`motion_matching::MotionMatchError` gained `BadCustomFeature(String)`: add an arm.
`RetargetOptions` and `RetargetSetup` gained `solver` and `foot_plant`: spread.
`foot_ik::PlantRelease` gained `FollowAfterLift`: a `match` without `_` needs a new arm.

`authoring::EditCurve` and `authoring::EditPropertyTrack` gained `handles`, the tangent mode and weights of each key:
spread. An empty list keeps the v0.9.1 tangents.

### regia_asset

`CpuMesh` gained `curvatures` and `CookedMesh` gained `stream_curvature`. Leave both empty for a mesh without curvature.
`MeshValidationError` gained `MismatchedCurvatureCount` and `CookedMeshValidationError` gained `CurvatureStream`: a
`match` without `_` needs new arms.

`MaterialAssetRon` gained `real_size_mm`, `card_maps`, `mesh_blend_px`, `silhouette_pom`, `weathering`
and `bent_normal_map`, and has no `Default`. Set the six to `None`. `bcn_decode::BcnKind` gained `Bc2` and is now `#[non_exhaustive]`:

```rust,ignore
match kind {
    BcnKind::Bc7 => decode_bc7(block),
    // the arms you already have
    other => return Err(unsupported(other)),
}
```

Meshes can carry a second UV set (ADR-16579) and one deform weight per vertex (ADR-15400):

| Item | What is new | Change |
|---|---|---|
| `CpuMesh` | `uv1` | Spread |
| `CookedMesh` | `stream_uv1`, `deform_weights` | No `Default`: `Vec::new()` for both |
| `LoadedMesh` | `deform_weights` | No `Default`: `Vec::new()` |
| `GpuMeshExtras` | `stream_uv1`, `deform_weights` | Spread |
| `MeshValidationError` | Variants `MismatchedUv1Count { uv1, vertices }`, `DeformWeightLength { len, vertices }` | Add arms |
| `CookedMeshValidationError` | Variants `Uv1Stream { len, vertices }`, `DeformWeights { len, vertices }` | Add arms |

`hot_reload::spawn_cooked_watcher` returns `ProjectWatcher` (ADR-16025). It is `notify::RecommendedWatcher` on every
platform except FreeBSD, so only code for FreeBSD that names the old type changes.

### regia_matgraph

`MaterialGraph` and `CompiledGraph` gained `domain` and have no `Default`. The surface domain is what every v0.9.1 graph
was:

```rust,ignore
// Old
MaterialGraph { /* your fields */ }
// New
MaterialGraph { /* your fields */ domain: GraphDomain::default() }
```

`CookedMaterialGraph` gained `permutations`, `level_branches` and `selected_level`. It has no `Default`: build it with
`CookedMaterialGraph::cook` or load it from its cooked bytes. `CookedGraphError` gained `UnknownTier`,
`DuplicateTier`, `UnknownLevel`, `BadBranch` and `Scheme`: a `match` without `_` needs new arms.

### regia_telemetry

`LiveRunnerState` gained `surface_access: &'static str`. Its `Default` still exists but is written by hand
(`LiveRunnerState impl Default`), so a spread works:

```rust,ignore
let state = LiveRunnerState { surface_access: "normal", ..Default::default() };
```

### regia_procgen

`plant::ExportSettings` gained `crown_light`: spread. `plant::PlantMeshSlot` gained `colors` and `leaf_groups` and has
no `Default`. Use its constructor:

```rust,ignore
let slot = PlantMeshSlot::new("bark", kind);
```

`biome::ecs::grass_rebake` takes the scene's `GrassCoverMap` as one more system parameter. An app that adds it as a system
has nothing to change.

`plant::WrittenPlant` gained `impostor`, the impostor atlas in the file (ADR-16896). You read it, so there is nothing to
change. An exporter of your own sets it to `None` when it writes no atlas.

### regia_quick

`draw2d::Draw2dSettings` gained `blend_space`: spread. `draw2d::Draw2dGpuStats` gained `draws` and `display_fallback`;
you read it, so there is nothing to change.

```rust,ignore
let settings = Draw2dSettings { blend_space, ..Default::default() };
```

### regia_2d

| Item | What is new | Change |
|---|---|---|
| `SpriteClip` | `fps` | Spread (`0.0` plays each frame for its own `duration_ms`, as before) |
| `AtlasSource` | `filter` | No `Default`: `AtlasFilter::Nearest` is the v0.9.1 look |
| `atlas::AtlasSpriteSource` | `normal` | No `Default`: `None` |
| `tilemap::TilesetDef` | `properties` | No `Default`: an empty map |
| `render::DrawSettings` | `scale_mode`, `smooth_scroll`, `snap_sprites`, `pixels_per_unit`, `filter`, `ui_resolution`, `lighting`, `lights`, `ambient`, `light_bands`, `shadow_segments`, `shadow_rows` | Spread |
| `batch::PreparedFrame` | `layers`, `normal_images`, `normal_batches`. Each entry of `batches` has a third part, the `Filter2d` | Unpack the third part |
| `Frame2dStats` | `lights_dropped` | You read it; nothing to change |

`SpriteClip` now holds a float, so it no longer implements `Eq` (`SpriteClip impl Eq`): compare it with `==`.
`render::DrawSettings impl Default` is written by hand now; calls to `default()` work unchanged. `extract_2d_frame` has
new parameters for the 2D configuration, tile maps and lights.

`load_2d_assets` also reads each sprite's `light::SpriteNormalMap`. The plugin adds the system, so only code that
schedules it changes.

### regia_ui

`scale::track_window_size` takes an optional `VirtualUiPixels`. The engine's plugin adds the system, so only code that
calls it directly changes.

`LayerStats` gained `reduced`, the number of layers drawn at a reduced scale (ADR-16019): spread in a test.
`icons::IconState` gained `downsampled`: the engine fills it, so only a struct literal changes. `icons::resolve_icons`
takes `Option<ResMut<IconAtlas>>`. The plugin adds the system, so only code that schedules it changes.

`WaterFields` gained `dry_half_life_s` (ADR-17430): spread. `None` keeps the current setting.
`UiPointer` gained `cursor_from_touch`: spread. `theme_tokens::TOKEN_SLOTS` has 14 entries instead of 11 (the accent
seed and its hover and pressed inks), so code that writes its type needs the new length or a slice:

```rust,ignore
let slots: &[TokenSlot] = &TOKEN_SLOTS;
```

`focus::ui_focus_navigation`, `parity_widgets::fill_parity_rows`, `parity_widgets::parity_widget_input`,
`parity_widgets::sync_color_pickers`, `parity_widgets::sync_parity_lists`, `parity_widgets::tree_view_drops`,
`scrollbar::scrollbars_update` and `theme::apply_themes` have new system parameters for the resolved theme and the touch state. `soft_cursor::drive_soft_cursor` has a new `SnapWorld`
parameter for the rectangles the cursor snaps to. The engine's plugin adds them all.

`TreeView::default().indent` is negative now, which means "follow the theme". Handle that if you read the field to place
something. A value you set keeps working.
The design tokens, the theme's token tables and the color type moved to the new crate `regia_style`. `regia_ui`
re-exports them at the same paths, so code that names a type or calls one of its methods compiles unchanged. Only three
conversions need an edit. They are methods of the trait `design_tokens::UiThemeTokens` now, so import it where you call
`design_tokens::DesignTokenFile::builtin_ui`, `design_tokens::DesignTokenFile::from_ui_theme_set` or
`design_tokens::DesignTokenFile::to_ui_theme_file`:

```rust,ignore
use regia_ui::design_tokens::{DesignTokenFile, UiThemeTokens};
```

`theme_tokens::TOKEN_SLOTS` has 14 entries instead of 11: the accent seed and its hover and pressed inks are new.

The systems `scale::apply_ui_accessibility` and `theme_runtime::sync_theme_accessibility` take the operating system's
accessibility settings and `FollowOsAccessibility`. Code that only adds them to a schedule does not change.

The moved items, which need no edit:

- `UiColor impl Clone`, `UiColor impl Copy`, `UiColor impl Debug`, `UiColor impl Default`, `UiColor impl Deserialize`,
  `UiColor impl PartialEq`, `UiColor impl Serialize`, `UiColor::BLACK`, `UiColor::TRANSPARENT`, `UiColor::WHITE`,
  `UiColor::from_hex`, `UiColor::from_srgb8`, `UiColor::lerp`, `UiColor::linear`, `UiColor::multiply`,
  `UiColor::with_alpha`, `UiColor`, `color::UiColor`.
- `design_tokens::ContrastCheckRow`, `design_tokens::ContrastCheckRow impl Clone`,
  `design_tokens::ContrastCheckRow impl Debug`, `design_tokens::ContrastCheckRow impl Deserialize`,
  `design_tokens::ContrastCheckRow impl PartialEq`, `design_tokens::ContrastCheckRow impl Serialize`,
  `design_tokens::ContrastLevel`, `design_tokens::ContrastLevel impl Clone`, `design_tokens::ContrastLevel impl Copy`,
  `design_tokens::ContrastLevel impl Debug`, `design_tokens::ContrastLevel impl Default`,
  `design_tokens::ContrastLevel impl Deserialize`, `design_tokens::ContrastLevel impl Eq`,
  `design_tokens::ContrastLevel impl Hash`, `design_tokens::ContrastLevel impl PartialEq`,
  `design_tokens::ContrastLevel impl Serialize`, `design_tokens::ContrastLevel::name`,
  `design_tokens::ContrastLevel::parse`, `design_tokens::ContrastReport`, `design_tokens::ContrastReport impl Clone`,
  `design_tokens::ContrastReport impl Debug`, `design_tokens::ContrastReport impl Deserialize`,
  `design_tokens::ContrastReport impl PartialEq`, `design_tokens::ContrastReport impl Serialize`,
  `design_tokens::ContrastReport::failures`, `design_tokens::ContrastReport::from_rows`, `design_tokens::ContrastRole`,
  `design_tokens::ContrastRole impl Clone`, `design_tokens::ContrastRole impl Copy`,
  `design_tokens::ContrastRole impl Debug`, `design_tokens::ContrastRole impl Deserialize`,
  `design_tokens::ContrastRole impl Eq`, `design_tokens::ContrastRole impl Hash`,
  `design_tokens::ContrastRole impl PartialEq`, `design_tokens::ContrastRole impl Serialize`,
  `design_tokens::ContrastRole::name`, `design_tokens::ContrastRole::required_ratio`,
  `design_tokens::DESIGN_TOKENS_FORMAT_VERSION`, `design_tokens::DESIGN_TOKENS_SUFFIX`,
  `design_tokens::DesignTokenError`, `design_tokens::DesignTokenError impl Clone`,
  `design_tokens::DesignTokenError impl Debug`, `design_tokens::DesignTokenError impl Display`,
  `design_tokens::DesignTokenError impl Error`, `design_tokens::DesignTokenError impl PartialEq`,
  `design_tokens::DesignTokenFile`, `design_tokens::DesignTokenFile impl Clone`,
  `design_tokens::DesignTokenFile impl Debug`, `design_tokens::DesignTokenFile impl Deserialize`,
  `design_tokens::DesignTokenFile impl PartialEq`, `design_tokens::DesignTokenFile impl Serialize`,
  `design_tokens::DesignTokenFile::contrast_report`, `design_tokens::DesignTokenFile::from_ron_str`,
  `design_tokens::DesignTokenFile::load_file`, `design_tokens::DesignTokenFile::mode_names`,
  `design_tokens::DesignTokenFile::resolve_mode`, `design_tokens::DesignTokenFile::resolve_token`,
  `design_tokens::DesignTokenFile::to_ron_string`, `design_tokens::DesignTokenFile::validate_all_modes`,
  `design_tokens::MAX_DESIGN_TOKEN_BYTES`, `design_tokens::ResolvedDesignToken`,
  `design_tokens::ResolvedDesignToken impl Clone`, `design_tokens::ResolvedDesignToken impl Debug`,
  `design_tokens::ResolvedDesignToken impl PartialEq`, `design_tokens::ResolvedMode`,
  `design_tokens::ResolvedMode impl Clone`, `design_tokens::ResolvedMode impl Debug`,
  `design_tokens::ResolvedMode impl PartialEq`, `design_tokens::ResolvedMode::bool_flag`,
  `design_tokens::ResolvedMode::color`, `design_tokens::ResolvedMode::evaluate_contrast`,
  `design_tokens::ResolvedMode::get`, `design_tokens::ResolvedMode::number`, `design_tokens::ResolvedMode::srgb8`,
  `design_tokens::ResolvedMode::text`, `design_tokens::SemanticContrastPair`,
  `design_tokens::SemanticContrastPair impl Clone`, `design_tokens::SemanticContrastPair impl Debug`,
  `design_tokens::SemanticContrastPair impl Deserialize`, `design_tokens::SemanticContrastPair impl Eq`,
  `design_tokens::SemanticContrastPair impl PartialEq`, `design_tokens::SemanticContrastPair impl Serialize`,
  `design_tokens::SemanticContrastPair::applies_to_mode`, `design_tokens::TokenTier`,
  `design_tokens::TokenTier impl Clone`, `design_tokens::TokenTier impl Copy`, `design_tokens::TokenTier impl Debug`,
  `design_tokens::TokenTier impl Deserialize`, `design_tokens::TokenTier impl Eq`,
  `design_tokens::TokenTier impl Hash`, `design_tokens::TokenTier impl Ord`, `design_tokens::TokenTier impl PartialEq`,
  `design_tokens::TokenTier impl PartialOrd`, `design_tokens::TokenTier impl Serialize`,
  `design_tokens::TokenTier::name`, `design_tokens::TokenTier::parse`, `design_tokens::WCAG_AAA_LARGE_TEXT`,
  `design_tokens::WCAG_AAA_NORMAL_TEXT`, `design_tokens::WCAG_AA_ICON`, `design_tokens::WCAG_AA_LARGE_TEXT`,
  `design_tokens::WCAG_AA_NORMAL_TEXT`, `design_tokens::format_resolved_value`, `design_tokens::format_token_value`.
- `theme_color_ops::Oklab`, `theme_color_ops::Oklab impl Clone`, `theme_color_ops::Oklab impl Copy`,
  `theme_color_ops::Oklab impl Debug`, `theme_color_ops::Oklab impl PartialEq`, `theme_color_ops::contrast_ratio`,
  `theme_color_ops::darken`, `theme_color_ops::from_oklab`, `theme_color_ops::lighten`, `theme_color_ops::mix`,
  `theme_color_ops::relative_luminance`, `theme_color_ops::to_hex`, `theme_color_ops::to_oklab`,
  `theme_color_ops::with_alpha`.
- `theme_file::TokenValue impl Clone`, `theme_file::TokenValue impl Debug`, `theme_file::TokenValue impl Deserialize`,
  `theme_file::TokenValue impl From`, `theme_file::TokenValue impl PartialEq`, `theme_file::TokenValue impl Serialize`,
  `theme_file::TokenValue::parse`, `theme_file::TokenValue`.
- `theme_tokens::Easing impl Clone`, `theme_tokens::Easing impl Copy`, `theme_tokens::Easing impl Debug`,
  `theme_tokens::Easing impl PartialEq`, `theme_tokens::Expr impl Clone`, `theme_tokens::Expr impl Debug`,
  `theme_tokens::Expr impl PartialEq`, `theme_tokens::Expr::parse`, `theme_tokens::Expr::references`,
  `theme_tokens::Op impl Clone`, `theme_tokens::Op impl Copy`, `theme_tokens::Op impl Debug`,
  `theme_tokens::Op impl Eq`, `theme_tokens::Op impl PartialEq`, `theme_tokens::ResolveError impl Clone`,
  `theme_tokens::ResolveError impl Debug`, `theme_tokens::ResolveError impl PartialEq`,
  `theme_tokens::TokenTable impl Clone`, `theme_tokens::TokenTable impl Debug`,
  `theme_tokens::TokenTable impl Default`, `theme_tokens::TokenTable impl PartialEq`,
  `theme_tokens::TokenTable::dangling_references`, `theme_tokens::TokenTable::get`, `theme_tokens::TokenTable::insert`,
  `theme_tokens::TokenTable::is_empty`, `theme_tokens::TokenTable::keys`, `theme_tokens::TokenTable::len`,
  `theme_tokens::TokenTable::resolve`, `theme_tokens::TokenTable::resolve_all`,
  `theme_tokens::TokenTable::resolve_expr`, `theme_tokens::Value impl Clone`, `theme_tokens::Value impl Debug`,
  `theme_tokens::Value impl PartialEq`, `theme_tokens::Value::as_color`, `theme_tokens::Value::as_duration`,
  `theme_tokens::Value::as_easing`, `theme_tokens::Value::as_number`, `theme_tokens::Value::as_text`,
  `theme_tokens::Value::kind`, `theme_tokens::Easing`, `theme_tokens::Expr`, `theme_tokens::Op`,
  `theme_tokens::ResolveError`, `theme_tokens::TokenTable`, `theme_tokens::Value`, `theme_tokens::parse_duration`,
  `theme_tokens::parse_hex_color`.
- `prelude::UiColor`.
- `theme_lint::pair_ratio`.

`loc_po::FtlBlock` gains `draft: Option<DraftOrigin>`. Set it to `None` for a reviewed message.

### regia_world

`hlod_voxels::HlodVoxelNode` gained `shape: u8` (ADR-16415): add `shape: 0` to a struct literal for the boxes of v0.9.1.
`hlod_voxels::HLOD_VOXELS_FORMAT_VERSION` is now 2, so compare with the constant and not with the number 1.

### regia_ai

`line_of_sight` returns `Option<RayHit>`. The fields are the same as before.

`LogicInbox` gained `payloads`: spread, and leave it empty for plain events. `logic_edit::LogicOp` gained
`SetActionParam { rule, action, key, value }`: add an arm.

### regia_nav

`det::grid::GridError` gained `BadStepLimit`, `BadDirectedLink`, `CellOutOfRange` and `DynamicMaskLength`. Add arms, or
print the error:

```rust,ignore
match grid_result {
    Ok(grid) => use_grid(grid),
    Err(error) => log::error!("navigation grid: {error}"),
}
```

### regia_editor.extension

`extension::events::EditorEvent` and `extension::events::EditorEventKind` gained `PropertiesChanged` (ADR-16856): add an
arm. `extension::events::EditorEventKind::ALL` is one entry longer, so use its `len()` instead of a fixed length.

- `ai.formation_set` reads `asset` from the project folder and refuses an absolute path or one that leaves the project
  (`path_outside_project`). It took any path before. Move the `.formation.ron` into the project and pass its relative path.
- `curves.export` with `write: true` answers `bad_value` when `format` is not the format of the file at `path`: `csv` for a
  `.csv` file, `ron` for any other. To convert a table, export it without `write` and save the text under a new name.
- `level.export_bake` answers `export_path_invalid` when the stamp beside the description names its bundle by a network
  path (`\\server\share`). Run `regia bake-gi` for such a bundle, or copy it to a local disk.
- `physics.debris_replay` replays at most 65,536 ticks and 64 impacts in a tick, whatever `max_ticks` and `max_impacts` ask
  for. A longer replay answers `debris_tick_budget`; call `regia_physics` from Rust for it.

## 6. Behavior that changed

These changes compile without an error. Check the ones that match your game.

### Scheduling

- Desktop builds run systems on several threads by default, in an order that gives the same result every run
  (`ScheduleExecutor::DeterministicParallel`). v0.9.1 ran them on one thread. Android, iOS and Steam Deck still do. To
  go back, insert the setting, or set the environment variable `REGIA_SCHEDULE_EXECUTOR`:

  ```rust,ignore
  app.insert_resource(ScheduleExecutorSetting::new(ScheduleExecutor::SingleThreaded));
  ```

- `REGIA_SESSION_RENDER=0` now runs without a window.
- In a test executable, `user_config_dir()` is a temporary folder unless `REGIA_CONFIG_DIR` is set.

### Netcode

- **Abuse bans are on.** A server bans an address for a while after repeated bad packets. Tune
  `ServerConfig::abuse`, or count without banning:

  ```rust,ignore
  let config = ServerConfig { abuse: AbusePolicy::off(), ..Default::default() };
  ```

  Bans on Steam and browser players now cover one player instead of the whole transport. Lift old bans on addresses
  that start with `fd52:6567:6961`, and ban those players again.
- **Port mapping is on** for a dedicated server that reads `server.toml` (section 2).
- **Host hand-off.** Call `ExternalInterpolator::reset_stream()` after `HandoffClient::resumed`, and build the promoted
  host with `.with_host_peer(plan.own_peer)`. In a two-player match the remaining client is now promoted when the host
  is lost, where v0.9.1 ended with `NoCandidate`.
- **Headings.** Angles sent through external replication can turn the short way around. Name the fields that hold
  radians: `interpolator.set_angle_fields(&[index])?`. Recorded rotation values that a test compares bit for bit need
  recording again.
- **Contact-lead drawn pose blending (opt-in, ADR-17379).** Games that draw a locally predicted vehicle colliding with
  remote interpolated vehicles can call `ExternalInterpolator::lead(key, weight)` (using `contact_approach_weight`
  with `ExternalInterpolator::lag_offset_m` to blend in before hulls meet) and `ExternalInterpolator::sample_with(key,
  render_tick, &predicted_fields, &mut out)` — or insert `NetContactLead` on an ECS proxy — so only entities in
  contact blend to their predicted pose and blend out smoothly over the prediction correction time. Unflagged entities
  are unchanged and bit-identical. When using contact lead, report each target's exact drawn tick (`sample_with`
  return value or `drawn_view_tick`) for lag compensation and bound it on the server with
  `bounded_view_time_with_lead` or `LagCompensation::validate_claim_with_lead`.
- A client's world holds one more engine resource, so entity indices can differ by one from v0.9.1. Do not store raw
  entity indices in tests or files.
- A relay may give away the slot of a client that is silent for more than 5 seconds while the relay is full.

### Physics

- The step is still `Strict` (one thread, the same result on every platform) unless you choose `Fast`.
- With the `physics-cross-platform-determinism` feature, `Fast` is refused and more of the math uses the
  cross-platform path. State hashes differ from v0.9.1, so record replays and pinned hashes again.
- Contact points changed for a sphere inside another shape and for boxes against convex hulls, and contact normals for
  capsules with the same axis. Check tuned stacks and vehicles.
- Add `on_remove` hooks for `RigidBodyHandle` and `ColliderHandle` before `PhysicsPlugin`.
- Without `PhysicsPlugin`, call `close_physics_event_frame` once per frame.
- `step_physics` profiling times were counted twice in v0.9.1. Halve old numbers before you compare.

### Rendering

| What changed | How to get the v0.9.1 result |
|---|---|
| Oceans and lakes sparkle in the sun (`glitter` is 0.25) | `WaterLook { glitter: 0.0, ..look }` |
| Boats leave wakes in the water surface | `WaterSettings { wake: false, ..settings }` |
| `WaterLook::cove()` has a narrower wet band (`wet_width` 0.8, was 3.0) | Set `wet_width: 3.0` |
| Eyes draw a tear film | `EyeShading { tear_weight: 0.0, ..eyes }` |
| A night sky with no moon or other light is dark, with stars | Add a sky body that gives light |
| Effects thin out above 128 live effects (fewer on small devices) | Insert `VfxCrowdCaps { enabled: false, caps: None }` |
| The Ultra and Cinematic desktop presets draw at most 2 planar reflections | Raise `RenderProfile::max_planar_reflectors` |
| Desktop Medium and higher presets cut the outline of materials that have a height scale (silhouette parallax, ADR-16683) | `RenderProfile { silhouette_pom: false, ..profile }` |
| Foliage with `FoliageDynamics` no longer also sways in the shader, and `field_drives_sway: true` now works | Remove `FoliageDynamics`, or set `field_drives_sway: false` |

Refraction of waves at the shore, blended mesh seams and hair-card maps are new and off by default. Compare your golden
images once after the upgrade, before you accept new ones.

### Water

- Water queries skip lava. A gameplay check that relied on `surface` finding lava has to look for it separately.
- Floating hulls are pushed by a new hull buoyancy system. Check boats that used your own workaround.

### Audio

- One cue starts at most 8 positional plays per tick, and a play that is out of range returns `None`. Lift the limit
  for one cue, or for all:

  ```rust,ignore
  audio.set_cue_starts_per_tick("rifle_shot", None);
  audio.set_default_cue_starts_per_tick(None);
  ```

- A server without sound hardware still mixes voices. Set `AudioSettings::headless` to `true` to stop that.

### Lua mods

- `math.sin`, `math.exp` and the other `math` functions give the same bits on every platform. Results can differ from
  v0.9.1 in the last digit. The `^` operator is not covered: use `math.pow` in lockstep code.
- `regia.emit_vec3` reads a missing component as 0.
- Read emitted events in the system set `LuaModsSet::DrainEmitted`.

### Procedural tools and assets

- Terrain `resample` filters when it shrinks a map. For the v0.9.1 result, call `resample_with_filter` with
  `ResampleFilter::Bilinear`.
- A `lava_tube` with a bend that is too tight returns `OpError::BadParam`, and CSG meshes have different triangles.
  Generate them again.
- Bad values in `.spring.ron` files and in plant indexes are refused when they load, not ignored.
- The base color image of a glTF `alphaMode: MASK` material keeps its coverage in the smaller mips, so leaves and fences
  no longer thin out with distance (ADR-17182). It cooks at its own path. To cook it as in v0.9.1, set `alpha_cutoff` to
  0.0 in the image's `.meta`.
- The CPU lighting bake takes fog and other media into account and refuses invalid ones. Bake again.

### Android

Run `regia package --platform android` again. The generated project has fixes for gamepad axes and window focus.

### Agent protocol

Many method results have new keys. A client that rejects unknown keys has to accept them.

## 7. Deprecated

Seven Rust items are deprecated (ADR-16908). They still work and the compiler names the replacement:

| Old | New |
|---|---|
| `RigidBodyHandle`, `BodyMarker` | `BodyHandle` |
| `RaycastHit` | `RayHit` |
| `ShapeCastHitInfo` | `ShapeHit` |
| `PhysicsWorld::step_rapier_simulation` | `PhysicsWorld::step_simulation` |
| `character::RapierCharacterQuery` | `character::PhysicsCharacterQuery` |
| `character::use_rapier_character_controller` | `character::use_physics_character_controller` |

Two Lua calls are deprecated. They still give the same answers and log one line per mod on first use:

| Old | New |
|---|---|
| `regia.positions` | `regia.shared_index()` |
| `index:build` | `regia.query_batch(index, spec, out)` with the shared index |

The host publishes the rows that the shared index reads, once per tick before mods run. Without them, `query_batch`
fails with `the shared index has no rows yet`:

```rust,ignore
mods.set_shared_rows(Some(SharedRows { entities, masks, radius, cell }))?;
```
