# Pipeline manifest (agents)

A pipeline manifest lists every render and compute pipeline a run created, so a later run can create the same
pipelines before its first window appears instead of compiling them on its first frames (ADR-14654). This page covers
recording, loading and replaying a manifest before the window opens (ADR-14836).

The file format is [`docs/formats/pipeline-manifest.md`](../../docs/formats/pipeline-manifest.md) (`.rpman`, v1).

## What an entry holds

One entry per distinct pipeline:

| Field | Meaning |
|---|---|
| `kind` | `pipeline` (a raw device creation: call site only), `render`, `compute` (outside a frame key, with descriptor text; this includes sites that pass no pipeline cache), `forward_set` (the forward pass's pipeline set), `gpu_driven_color`, `gpu_driven_depth`, `frame` (a frame configuration the renderer drew, for replay; no creations) |
| `key` | The cache key the frame used (empty when the site has none) |
| `site` | The source location that created it (`file:line:column`) |
| `desc` | Canonical descriptor text: label, entry points, targets, primitive, depth-stencil, samples |
| `tags` | Every usage tag active at one of its creations (a level or menu name) |
| `created` | How many times the run created it (saturating) |
| `first_frame`, `last_frame` | The main view's frame clock at its first and last creation |

The manifest's key names the device and build: backend, PCI vendor and device, driver, driver info, wgpu version,
engine build and a hash of the shader sources. A session started without a key takes it from the next frame the main
view renders.

## Rust

<!-- ignore-reason: `renderer` and `adapter` are the host's own `FrameRenderer` and wgpu adapter -->
```rust,ignore
// Record from the next frame on; the device key comes from that frame.
renderer.record_pipeline_manifest("cache/opening.rpman")?;
regia_render::pipeline_manifest::set_tags(&["main_menu"]);
// ... render the opening frames ...
let manifest = renderer.take_pipeline_manifest(); // saved to cache/opening.rpman

// A later run, after its device exists:
let key = regia_render::pipeline_manifest::ManifestKey::for_adapter(&adapter.get_info());
let loaded = regia_render::pipeline_manifest::load_file("cache/opening.rpman".as_ref(), Some(&key));
if let Some(reason) = &loaded.rejected {
    tracing::info!(code = reason.code(), %reason, "pipeline manifest not used");
}
let menu = loaded.manifest.with_tag("main_menu");
```

The recorder is process-wide: one session lists the pipelines of every renderer in the process. Recording off costs one
atomic load per pipeline creation. `PipelineManifest::merge` adds another run's entries (same key only; a different key
answers `key_mismatch`), and `prune_before(frame)` drops entries last used before a frame.

## Replay before the window

A launch with a manifest from an earlier run opens its GPU device before the window, replays the manifest while it
loads, and lets the window adopt both, so the first frame finds its pipelines built (ADR-14836).

<!-- ignore-reason: fragment of a game's startup: `app`, `render_settings` and `cache_dir` come from the game -->
```rust,ignore
use regia_render::{RenderDevice, ReplaySettings, pipeline_cache, pipeline_manifest, replay_pipeline_manifest_with};

// Before the window: the persistent pipeline cache, then the device the window will draw on.
pipeline_cache::set_directory(Some(cache_dir));
let device = RenderDevice::early(&render_settings)?;
let key = pipeline_manifest::ManifestKey::for_adapter(&device.adapter.get_info());
let loaded = pipeline_manifest::load_file("cache/opening.rpman".as_ref(), Some(&key));

// On a thread of its own while the game imports its content (replay blocks until done).
let replay_device = device.clone();
let replay = std::thread::spawn(move || {
    let settings = ReplaySettings::for_render_settings(&render_settings);
    replay_pipeline_manifest_with(&replay_device, &loaded.manifest, &settings)
});
app.insert_resource(device); // the window host draws on it instead of opening its own

// Before the first frame:
let mut replay = replay.join().expect("replay thread");
replay.hand_to(app.world().resource::<regia_render::PipelineWarmQueue>());
```

`RenderDevice::early(settings)` chooses the adapter, features and limits the window host would (`REGIA_GPU_INDEX` and
the other `REGIA_GPU_*` variables included) and asks for the ray queries and texture table the settings' profile uses.
It needs no window, so on Android it can open before the first `resumed`. If its adapter cannot present to the window's
surface, the window host drops it and opens its own device (a warning in the log); the replayed pipelines are then
built again on the first frames.

A recording session notes every distinct frame configuration a renderer draws as a `frame` entry: the target format
and size, the frame's flags and lights, the quality, post and fog settings, and the material and draw shape of each
mesh. `replay_pipeline_manifest` draws each one twice with stand-in quads on the warm helpers, offscreen. The window
adopts the pipelines through `PipelineReplay::hand_to(&queue)` (the renderer of another device is dropped) or
`take_renderer()` with `FrameRenderer::adopt_warm_pipelines`.

An entry replay cannot use is skipped, never an error. `PipelineReplay::skipped` lists them and `skipped_by_code()`
counts them:

| Code | Why the entry was not replayed |
|---|---|
| `other_device` | The manifest was recorded on another backend, device, driver, wgpu version, engine build or shader set (every entry) |
| `unreadable` | The frame recipe does not parse |
| `settings` | No candidate in the `ReplaySettings` prints the recipe's quality, post or fog: add the game's with `ReplaySettings::for_render_settings` or `with_quality` / `with_post` / `with_fog` |
| `render_failed` | Drawing the recipe failed (the detail has the error) |

What a recipe does not hold is not replayed: material graphs (warm them with `prewarm_material_graphs`), textures,
outdoor and glass settings, gizmos and extension passes. A window whose surface format differs from the recorded one
builds its format-dependent pipelines on its first frames.

## Loading never fails

`load` and `load_file` always answer a `ManifestLoad`: the usable `manifest`, `skipped_unknown` (entries of a kind this
build does not know, left out while the rest load) and `rejected`, the reason the whole file was left out. A rejected
file loads as an empty manifest; record it again.

| Code | Why the file loaded empty |
|---|---|
| `truncated` | Shorter than its header or than the body length the header declares |
| `bad_magic` | Not a manifest file |
| `unsupported_version` | A format version this build does not read |
| `too_large` | The header declares a body over 64 MiB |
| `trailing_bytes` | Bytes after the declared body |
| `checksum_mismatch` | The body does not match its BLAKE3 checksum |
| `malformed` | The body does not parse |
| `key_mismatch` | Recorded on another backend, device, driver, wgpu version, engine build or shader set; the message names the field and both values |
| `io` | The file could not be read |

## Agent methods

`render.pipeline_manifest {}` reports the session: `recording`, `path`, `entries`, `creations`, `key_known`, `tags`,
`format_version` and `extension`.

```json
{ "jsonrpc": "2.0", "id": 1, "method": "render.pipeline_manifest", "params": {} }
```

```json
{ "jsonrpc": "2.0", "id": 1, "method": "render.pipeline_manifest_record",
  "params": { "path": "manifests/opening.rpman", "tags": ["main_menu"] } }
```

`render.pipeline_manifest_record { path, tags?, misses_only? }` starts a session that saves to `path` when it stops.
`path` must end in `.rpman` and lie under the project, the temp directory or an `output_roots` entry (otherwise F0002
with `path_outside_project`). A session already recording is stopped and saved first; the answer reports it under
`replaced` (`path`, `entries`, `creations`, `saved_bytes`, `save_error`, `key`). `misses_only: true` (record only the
pipelines a replay missed) answers F0011: not supported yet.

`render.pipeline_manifest_stop { entries? }` ends the session and saves it: `stopped`, `path`, `entries`, `creations`,
`saved_bytes`, `save_error` (the save's error text, or null) and `key`; with `entries: true` also `list` (at most 4096
entries) and `truncated`. With no session recording it answers `{ "stopped": false }`.

```json
{ "jsonrpc": "2.0", "id": 2, "method": "render.pipeline_manifest_stop", "params": { "entries": true } }
```

```text
render.pipeline_manifest {}                         # { recording, path, entries, creations, key_known, tags, ... }
render.pipeline_manifest_stop {"entries": true}     # { stopped, path, entries, creations, saved_bytes, list, ... }
```

```json
{ "jsonrpc": "2.0", "id": 2, "method": "render.pipeline_manifest_replay",
  "params": { "path": "manifests/opening.rpman" } }
```

`render.pipeline_manifest_replay { path }` loads the manifest against the app's device, draws its frames on the warm
helpers (the call returns when they are built) and queues the renderer for the window: `path`, `rejected` (null, or
the load's `code` and `message`; the file then replays nothing), `entries`, `recipes`, `replayed`, `skipped` (counts by
code), `pipelines_created`, `ms` and `handed` (whether the renderer was queued for the window).

Errors: F0002 names the parameter; F0011 for `misses_only: true`, and for `render.pipeline_manifest_replay` in an app
without a render device.

## Driver pipeline cache

The manifest records on every backend. The driver binary cache is separate: Regia's persistent `pipeline_cache` uses
wgpu's `PipelineCache`, which wgpu 30 implements on Vulkan only (Metal has an empty stub; DX12 and GL have none), so
other backends compile from source when a replay creates a pipeline.
