# Upgrading a project from v0.9.1 to the weekly releases

This guide covers what changes for a project made with v0.9.1 when it moves to the weekly releases. A weekly has a date
as its tag (`YYYY.MM.DD`); the first is `2026.12.24` ([how releases work](../versions.md#how-releases-work)). The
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
   - **Git dependency:** change the `tag` of every engine dependency, and of the engine lines under
     `[patch.crates-io]`, by hand:

     ```toml
     regia = { git = "<engine url>", tag = "2026.12.24" }
     ```

     Do not pass a date tag to `--engine git:<url>#<tag>`. The command reads the date as an engine version and stops
     with `engine_source_version_mismatch`. With the tag set by hand, `upgrade-project` prints the warning
     `engine_pin_stale` for the same reason, and you can ignore it.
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
| `cue` (`.cue.ron`) | 3 → 4 | New steal policy `Random` (ADR-16443) | Run `--write` (version number only; comments are kept). A file that names `Random` below version 4 is refused |
| `input-overrides` (`user://input_overrides.ron`, `user://input_profiles/<name>.ron`) | 3 → 4 | Mouse-wheel sources and raw joystick axes and buttons | Nothing: a player's file is upgraded when it loads. A version 5 file from a development build is refused and renamed to `.bad-<n>`, so that player starts from the default bindings |
| `launch-profiles` (`config/launch_profiles.ron`) | 1 → 2 | New launch target `External`, with `program`, `working_directory` and `environment` (ADR-16404) | Run `--write` |
| `luamod` (`luamod.ron`) | 1 → 2 | Optional `parallel_tick` (ADR-16075) | Run `--write` (version number only) |
| `material` (`.material.ron`) | 8 → 9 | Optional `real_size_mm`, `card_maps` (ADR-15797) and `mesh_blend_px` (ADR-16524) | Run `--write`, then cook. A version 8 file that already sets one of these fields is refused |
| `matgraph` (`.matgraph.ron`) | 7 → 8 | Optional `domain`, for graphs that draw particles (ADR-16099) | Run `--write` (version number only) |
| `net-settings` (`config/net.ron`) | 5 → 6 | `prediction.input_delay`, off by default (ADR-16447) | Run `--write` |
| `post-volume` (inside `.level.ron` and `.prefab.ron`) | 3 → 4 | Photographic grade: curves, color mixer, wheels and local tone. New tonemap `None` | Run `--write`. The new fields start neutral |
| `server-toml` (`server.toml`) | 4 → 5 | `[net] port_mapping`, `true` by default (ADR-15967) | Run `--write`. Set it to `false` if the server must not ask the router to open a port |
| `spring` (`.spring.ron`) | 1 → 2 | Optional `joint_limits`: `joint`, `cone_half_angle`, `twist_min`, `twist_max`, in radians (ADR-15797) | Run `--write` (version number only) |
| `terrain-layers` (`.terrain.layers.ron`) | 5 → 6 | Optional `aspect` and `curvature` filters per layer (ADR-16307, ADR-16314) | Run `--write` (version number only) |
| `validation` (`config/validation.ron`) | 1 → 2 | `write_check: (mode: Report, block_play_on: Error)` checks files as they are saved (ADR-16449) | Run `--write` |
| `vfx` (`.vfx.ron`) | 9 → 10 | Spawn shape `Ring`, `ground_follow`, particle `texture`, `uv_rects`, `material` and `graph`, premultiplied blend (ADR-16077, ADR-16083, ADR-16099) | Run `--write`. A version 9 file that names one of the new fields is refused |
| `weather` (`config/weather.ron`) | 1 → 2 | Dust, ash and custom particulates | Run `--write` (version number only) |

New source formats, all at version 1. There is nothing to migrate:

- `corridor` (`.corridor.ron`): cut and fill along a spline, for roads and rails (ADR-16089).
- `terrain-layer-rules` (`.layerrules.ron`): rules that paint terrain layers (ADR-16093).
- `tune` (`.tune.ron`): presets for live tuning dials (ADR-16389).

One format matters only inside the engine repository, not in a game project:

| Format | v0.9.1 → weekly | What changes |
|---|---|---|
| `agent-task` | 1 → 2 | The engine's agent evaluation tasks |

## 3. Cooked files, recordings and editor files

| Format | v0.9.1 → weekly | What to do |
|---|---|---|
| `motiondb` (`.motiondb.ron`) | 2 → 3 | Run `--write`. Adds optional per-clip `custom_features` (ADR-15797). The cooked motion database stays at version 4 |

- Cooked materials move to version 10. Older cooked materials (versions 4 to 9) still load. Cook again to use the new
  material fields.
- `playtest-telemetry` (`.rgnt`, version 1) is a new recording of a playtest (ADR-16174).
- `history-markers` (`.regia/history/markers.ron`, version 1) holds named points in the editor's undo history
  (ADR-16448). It belongs to one machine, so keep it out of version control.
- `regiabundle` (`.regiabundle`, version 1) packs a hand-off to another person or tool into one file.

`regia upgrade-project` has nothing to rewrite in these new files.

## 4. The network wire

Release clients and servers together. The rules below matter if you cannot.

- The `regia_net` protocol is version 5 and still accepts version 4 peers. The wire version stays 7.
- `range-delta` (version 1) and `handoff-route` (version 2) are new wire formats, not files. `range-delta` sends only
  the changed byte ranges of a snapshot (ADR-16100). `handoff-route` adds a relay route to a live hand-off
  announcement (ADR-16153). A v0.9.1 client refuses an announcement that carries a relay route.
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

### regia_render

New fields:

| Item | New fields | Change |
|---|---|---|
| `RenderProfile` | `parallel_encode`, `mesh_blend`, `max_planar_reflectors` | `..RenderProfile::from_preset(preset)` |
| `FrameQuality` | `parallel_encode`, `mesh_blend` | Spread |
| `LabMaterial` | `card_maps`, `season_remap`, `sky_mesh`, `mesh_blend_px` | `..LabMaterial::EMPTY` |
| `HardSurfaceFactors` | Second detail layer: `detail_uv_scale_b`, and the slope, height and triplanar pairs | `..HardSurfaceFactors::OFF` |
| `PostSettings` | `lens_weather` | Spread |
| `PostOverrides` | One `Option` per photographic grade control | Spread (`None` keeps the camera's value) |
| `ColorGrade` | `photo` | Spread |
| `EyeShading` | `tear_roughness`, `tear_weight`, `meniscus_strength`, `meniscus_v`, `meniscus_width` | Spread |
| `PlanarReflectionSettings` | `reduced_quality`, `roughness_blur` | Spread |
| `FogSettings` | `underwater`, `airless` | Spread |
| `VolumetricFogSettings` | `max_distance_m` | Spread |
| `CloudSettings` | `droplet_diameter_um` | Spread |
| `OutdoorParams` | `sky_flash` | Spread |
| `DdgiSettings` | `moving_caster_frames`, `moving_caster_hysteresis` | Spread |
| `gi_denoise::GiDenoiseSettings` | `fast_frames`, `fast_band`, `fast_floor`, `fast_restart` | Spread |
| `TextureViewSettings` | `material_level` | Spread |
| `ExtractedFrame` | `water_volumes`, `resolution_reason`, `probe_updates_per_frame` | Spread |
| `AdapterProfile` | `total_ram_mib`, `ios`, `ios_simulator` | No `Default`: name the fields (`None`, `false`, `false`) |
| `FrameExtent` | `resolution_reason` | No `Default`: name the field |

Fields added to results that the engine fills in and you read: `DrawListStats` (`overrides`), `GpuTimings`
(`canopy_medium_fill_ms`, `canopy_medium_derive_ms`), `HitchFrame` and `HitchSpike` (`acquire_ms`, `present_ms`),
`TextureViewStats` (`material_swaps`), `foliage_dynamics::tiers::FoliageGpuMs` (`measured`),
`gi_denoise::scenario::GiDenoiseReport` (four `moving_shadow_*` fields) and `gi_denoise::scenario::GiScenario`
(`shadow_speed`). If a test builds one by hand, name the new fields or spread the types that have a `Default`.

New variants:

| Item | Change |
|---|---|
| `Reflection` | `Planar` gained `reduced_quality: bool` and `roughness_blur: f32` |
| `TonemapOperator` | New `None`; now `#[non_exhaustive]` |
| `DetailUv` | New `MeshUv1`; now `#[non_exhaustive]` |
| `GraphSlot` | New `BeforeBlended`; now `#[non_exhaustive]` |
| `ForwardFamily` | New `DetailUv1`. `ForwardFamily::EVERY` has 11 entries (was 10) |
| `restir_di::cpu::Candidates` | New `Power(&LightTree)` and `Tree(&LightTree)` |
| `gi_denoise::scenario::GiScenarioKind` | New `MovingShadow`. `gi_denoise::scenario::GiScenarioKind::ALL` has 5 entries (was 4) |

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

`FORWARD_EXTRA_BLOCKS` has 8 entries (was 7). Use its `len()` or a slice instead of a fixed array length.

Systems with new parameters: `extract_frame`, `extract_render_overrides`, `render_planar_reflections`,
`render_texture_views` and `foliage_dynamics::system::update_foliage_dynamics`.

### regia_net

New fields:

| Item | New fields | Change |
|---|---|---|
| `ServerConfig` | `abuse`, `compatible_builds` | Spread |
| `PredictionSettings` | `input_delay` | Spread (the default adds no delay) |
| `HitFilter` | `bits`, `rewound_predicate` | Spread |
| `external_replication::ExternalConfig` | `budget_order` | Spread (`ExternalBudgetOrder::Priority` is the v0.9.1 order) |
| `lobby::hub::HubClientConfig` | `limits` | Spread |
| `lobby::hub::HubSettings` | `owner_timeout_ms` | Spread |
| `server_host::ServerSettings` | `port_mapping` | Spread |
| `handoff::HandoffSuccessorRow` | `route` | Spread |
| `handoff::PromotionPlan`, `handoff::ResumeTarget`, `handoff::RosterEntry` | `route` | No `Default`: name the field, as below |
| `lagcomp::HistoryTick`, `lagcomp::HitReport`, `LagHit` | `bits` | No `Default`: `bits: 0` |
| `lagcomp::QueryRecord` | `bits_mask`, `bits_equals`, `bits_filtered` | No `Default`: `None`, `None`, `0` |
| `NetStatus` | `refusal`, `local_seat`, `tables` | No `Default`: `None` for all three |
| `replication::GatheredConn` | `removal_runs` | No `Default`: name the field |

```rust,ignore
// Old
let target = ResumeTarget { addr, /* ... */ };
// New: a direct connection, as before
let target = ResumeTarget { addr, /* ... */ route: SuccessorRoute::Direct(addr) };
```

Counters and status that you read gained fields: `LinkStats` (`pacing`, `paced_bytes`, `pacing_delay_ms`),
`predict::PredictionStats` (`resim_ticks_max`, `resim_capped`), `relay::RelayStatus` (`reclaimed`, `send_dropped`),
`status::EndpointTotals` (`abuse_strikes`, `abuse_bans`), `replication::StateCounters` (removal and spawn-template
counts), `replication::ClientStateCounters` (`template_spawns`), `external_replication::ExternalClientCounters`
(`defer_sent`, `hidden`, `charged_bytes`, `charge_clamped_bytes`, `multi_sends`, `merged_baselines`),
`external_replication::ExternalClientStats` (`join`) and `external_replication::InterpolatorCounters` (`stale`,
`resets`).

New variants. Add an arm for each one, or a `_` arm:

| Item | New variants |
|---|---|
| `ServerEvent` | `AbuseBanned { addr, block, reason, ban_s }` |
| `handoff::HandoffError` | `BadRoute`, `RouteIdentity`, `RoutePending` |
| `external_replication::ExternalError` | `StaleStream { seq }` |
| `migration::JournalError` | `AckPastNewest { tick, newest }` |
| `host_check::Reachability` | `ReachableSameIp` |
| `lobby::hub::HubNotice` | `Operator(Option<String>)` |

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

`DeformOp`, `DeformOpMm` and `DeformTxError` were added and changed after v0.9.1. A v0.9.1 project cannot use them, so
there is nothing to change.

Systems with new parameters: `extract_runtime_scatter`, `grass::trample_run::update_grass_trample` and
`water_body::plugin::sync_water`.

### regia_script_lua

The parts that connect Lua to the ECS are behind the new Cargo feature `ecs`. It is on by default, so most projects
change nothing. If you use `default-features = false`, add it:

```toml
regia_script_lua = { workspace = true, default-features = false }                      # old
regia_script_lua = { workspace = true, default-features = false, features = ["ecs"] }  # new
```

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

### regia_physics

| Item | What is new | Change |
|---|---|---|
| `PhysicsSettings` | `execution` | Spread |
| `PhysicsStats` | `step_times` | You read it; spread in a test |

```rust,ignore
// The default is Strict: one thread, the same result on every platform.
let settings = PhysicsSettings {
    execution: PhysicsExecution { mode: PhysicsMode::Fast, ..Default::default() },
    ..Default::default()
};
```

Use `Fast` only where every peer runs the same binary, never for lockstep between platforms.

Systems with new parameters: `step_physics` and `debug_draw::collect_physics_debug`.

### regia_framework

`season::SeasonLook` gained `remap`. It has no `Default`:

```rust,ignore
let look = SeasonLook { leaf_fall: 0.4, ..SeasonLook::NEUTRAL };
```

`buoyancy::apply_buoyancy` has new parameters for the wake field and the water settings. `buoyancy::apply_hull_buoyancy`
is a new system that changed after v0.9.1, so there is nothing to change. The framework's plugin adds both.

### regia_audio

`AudioSettings` gained `output_sample_rate` and `world_seed`: spread. `StealPolicy` gained `Random`: add an arm.

```rust,ignore
let settings = AudioSettings { voice_limit: Some(64), ..Default::default() };
```

`ambience_bed_sync` takes `Option<ResMut<AmbienceBed>>`. Only code that calls the system directly changes.

### regia_animation

`SpringChain` gained `joint_limits`: spread. `motion_matching::EntrySource` gained `custom_features` and has no
`Default`:

```rust,ignore
let chain = SpringChain { enabled: true, ..Default::default() };
// EntrySource: keep the fields you set, and add
custom_features: Vec::new(),
```

### regia_asset

`MaterialAssetRon` gained `real_size_mm`, `card_maps` and `mesh_blend_px`, and has no `Default`. Set all three to
`None` for the v0.9.1 look. `bcn_decode::BcnKind` gained `Bc2` and is now `#[non_exhaustive]`:

```rust,ignore
match kind {
    BcnKind::Bc7 => decode_bc7(block),
    // the arms you already have
    other => return Err(unsupported(other)),
}
```

### regia_matgraph

`MaterialGraph` and `CompiledGraph` gained `domain` and have no `Default`. The surface domain is what every v0.9.1 graph
was:

```rust,ignore
// Old
MaterialGraph { /* your fields */ }
// New
MaterialGraph { /* your fields */ domain: GraphDomain::default() }
```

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

### regia_quick

`draw2d::Draw2dSettings` gained `blend_space`: spread. `draw2d::Draw2dGpuStats` gained `draws` and `display_fallback`;
you read it, so there is nothing to change.

```rust,ignore
let settings = Draw2dSettings { blend_space, ..Default::default() };
```

### regia_nav

`det::grid::GridError` gained `BadStepLimit`, `BadDirectedLink`, `CellOutOfRange` and `DynamicMaskLength`. Add arms, or
print the error:

```rust,ignore
match grid_result {
    Ok(grid) => use_grid(grid),
    Err(error) => log::error!("navigation grid: {error}"),
}
```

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
- The CPU lighting bake takes fog and other media into account and refuses invalid ones. Bake again.

### Android

Run `regia package --platform android` again. The generated project has fixes for gamepad axes and window focus.

### Agent protocol

Many method results have new keys. A client that rejects unknown keys has to accept them.

## 7. Deprecated

No Rust item is deprecated in the first weekly. Two Lua calls are. They still give the same answers and log one line
per mod on first use:

| Old | New |
|---|---|
| `regia.positions` | `regia.shared_index()` |
| `index:build` | `regia.query_batch(index, spec, out)` with the shared index |

The host publishes the rows that the shared index reads, once per tick before mods run. Without them, `query_batch`
fails with `the shared index has no rows yet`:

```rust,ignore
mods.set_shared_rows(Some(SharedRows { entities, masks, radius, cell }))?;
```
