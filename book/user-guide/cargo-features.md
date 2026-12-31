# Cargo features

Every Cargo feature of the engine crates is listed, with what it does and its guide page, in § 1 of the
[coverage map](../COVERAGE.md); `cargo xtask book-coverage` fails when a crate gains a feature with no row there
([book coverage](../agents/book-coverage.md)). This page says which ones a game chooses.

## What a game turns on

A game depends on `regia`. Its default features (`agent`, `ui`, `quick`) suit development: the agent server, the
runtime UI and the one-file app helpers. Shipping builds turn the defaults off (`regia package` does it) unless the game
opts back in. The optional ones a game may add:

| Feature | When |
|---|---|
| `steamworks` | The game ships on Steam (`regia::steam` with the Steamworks client; the build needs `STEAM_SDK_LOCATION`, and Android builds it as a no-op) |
| `steam` | The Steam API without the Steamworks client (`regia::steam`, every call reports Steam unavailable): engine tests and CI boxes without the SDK; `regia package --steam` refuses it unless `--allow-steam-stub` |
| `crash` | The game uploads crash reports (`regia::crash`, with the `https://` transport) |
| `update` | The game updates itself: `regia::update` verifies a signed update manifest ([format](../../docs/formats/update-manifest-v1.md)), decides whether to install, and unpacks the archive safely; `regia::update::Checker` fetches the manifest and archives over HTTPS from locations the game supplies (no defaults), with `regia_update/github` for a GitHub-style release list. Release tools add `regia_update/signing` to sign manifests |
| `net` | The game uses client-server replication (`regia::net`) |
| `voice-net` | The game carries voice chat over `regia::net` (`regia::net::voice`, implies `net`) |
| `voice-opus` | Voice chat speaks Opus (`regia::media::voice_opus`, implies `media`) |
| `voice-denoise-rnn` | Voice chat's `strong` noise suppression runs its recurrent network (without it, `strong` runs as `light`) |
| `physics2d` | The game uses 2D bodies and colliders |
| `frame-gen` | FSR 3 frame generation: an interpolated frame between every two rendered ones, desktop only, off until the game or an agent enables it (`render.set_frame_gen`) |
| `dev-assets` | Dev runs only (`regia run --dev`): never in a shipped build |
| `static-dxc` | Windows builds that use the DX12 fallback with the statically linked DXC |
| `accesskit` | The game's UI talks to the player's screen reader (AT-SPI, UI Automation, NSAccessibility; [Accessibility](accessibility.md)) |
| `upstream-wgpu-hal` | The game builds without the root `[patch.crates-io]` table and accepts the crates.io wgpu-hal and naga, losing the engine's fixes in them ([Root patch table](project-structure.md#root-patch-table)) |

`regia_dylib` has the same features and forwards each to `regia`: the editor's hot-reload build links the engine
through it ([hot reload](hot-reload.md)).

## Internal features

Some features exist for the engine's own tests and tools and are never turned on by a game:

- `regia_render/test-hooks`: out-of-memory hooks (`texture_stream::inject_stream_texture_oom`,
  `inject_stream_upload_oom`, `gpu_health::release_texture_mip_hold`) that allocate a huge texture on purpose. The
  renderer's own tests turn it on through a dev-dependency.
- `regia_agent/reference-trace` and `denoise`, `regia_pt/denoise`: desktop tools only (the reference path tracer and
  the native OIDN denoiser).
- `regia_ecs/debug_names` and `regia_app/debug_names` (on by default): keep system and component names for the agent
  protocol, the profiler and `App::shuffle_schedules`; a shipping build may turn them off.
