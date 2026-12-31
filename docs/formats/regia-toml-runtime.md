# `Regia.toml` `[runtime]` table

Project settings the running game applies at start-up (`docs/specs/11` §§ 2-3, ADR-7070). Rust:
`regia_framework::project_runtime::ProjectRuntimeConfig`, read once by `ProjectRuntimePlugin` (part of
`regia::DefaultPlugins`) from the project root (`$REGIA_PROJECT` or the nearest `Regia.toml`).

```toml
[runtime]
pause_on_focus_loss = false
keep_screen_on = false
```

| Key | Default | Meaning |
|---|---|---|
| `pause_on_focus_loss` | `false` | `true` inserts `regia_platform::PauseOnFocusLoss(true)`: gameplay `Time` pauses while the primary window is out of focus and resumes on focus gain (only a pause it set itself is lifted). |
| `keep_screen_on` | `false` | `true` inserts `regia_platform::KeepScreenOn(true)`: Android keeps the display awake (`FLAG_KEEP_SCREEN_ON`); no effect on desktop. |

The table and both keys are optional, so manifests without them read as before: no version bump. A `false` key leaves a
value the game set in code alone. Unknown keys are ignored. A key of the wrong type logs `runtime_settings_invalid` and
the defaults apply. The agent's `settings.get` reports the live values under `runtime`.

A packaged game has no loose `Regia.toml`: `regia package` copies the table as the `runtime` object of `build_info.json`
(beside the executable; the APK assets root on Android), and `ProjectRuntimePlugin` reads it from there when no manifest
is found, the way `[boot]` and `[game]` travel (ADR-7893, ADR-13677).

# `Regia.toml` `[terrain]` table

Settings of the terrain cook (spec 122 § 14.4, ADR-16872). Rust: `regia_asset_pipeline::terrain_mesh_layers::project_voxel_cap`.

```toml
[terrain]
voxel_field_cap_mib = 1024
```

| Key | Default | Meaning |
|---|---|---|
| `voxel_field_cap_mib` | `1024` | The most memory the voxel field of one map may take, MiB, a whole number from 1 to 1048576. A map over it does not cook (`voxel_over_budget`). |

The nearest `Regia.toml` above the map's `.meshlayers.ron` counts, and only for a map with voxel volumes. A value that
does not read stops that cook with `voxel_field_cap_invalid`.
