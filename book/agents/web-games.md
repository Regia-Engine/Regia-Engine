# Web games (agents)

Regia games running in a browser. Spec: `docs/specs/141-web-games.md` (ADR-11301); this page covers the runtime
host of phase P0 (ADR-11334, plan row W01). The product viewer's player is a different thing:
[Web player](web-player.md).

**Status: W01 core proof.** The browser host runs a real ECS game plugin on the core ECS/app/platform graph.
The sections below cover the renderer and the development browser agent bridge as well. Each host reports
only the capabilities it implements; the bridge does not make an unavailable runtime feature available.

## The host

`regia_web_game::WebGameHost` owns one game `App`. A page (or a test) calls it once per `requestAnimationFrame` with
the callback timestamp:

- the gap since the previous callback is fed to the app as one fixed-duration frame, so the app never reads a wall
  clock; gaps longer than 250 ms (a hidden tab) are clamped, so a resumed page never replays a backlog of ticks;
- the app's `FixedTime` runs the fixed ticks (60 Hz by default, at most 5 per frame), apart from the display rate;
- after each frame the host runs one turn of its task queue;
- `destroy()` (or the game's own `AppExit`) closes the task queue, drops the app and refuses every later callback.
  Callbacks carry a token, so a callback from an earlier start or another host on the same page is refused too.

The same game plugin runs in a plain native `App`: `regia_web_game::fixture::native_app` is the native harness of the
shared fixture, and the tests compare both hosts' game state frame for frame.

## Tasks

`regia_web_game::TaskQueue` is the cooperative executor of the browser build. It never blocks: no `block_on`, no
threads, no clock reads. Each turn polls every woken task at most once, round robin, up to a poll budget; long work
awaits `yield_now()` between bounded units. A task's value installs into the game's `World` only when its
`CancelToken` was not cancelled. Browser callbacks (fetch, storage, timers) hand values over through `oneshot` ports;
a value that arrives after its task was cancelled, or after the host was torn down, is refused and counted
(`LateCompletions`).

## Seams for later phases

`regia_web_game::seams` defines the asynchronous interfaces the asset and storage lanes implement:

- `ByteSource::fetch(SourceRequest { path, max_bytes })`: package-relative paths only (no scheme, query, `..` or
  empty segment);
- `SaveStorage::read` / `write` per `SaveSlot` (lowercase ascii, digits, `_`, `-`; 1 to 64 bytes); a write either
  commits or leaves the previous save readable.

`MemorySource` and `MemoryStorage` are the in-memory doubles, with offline, quota and unavailable switches for
failure-path tests.

## Error codes

Lowercase codes this crate reports (`regia_web_game::ERROR_CODES`):

| Code | Meaning |
|---|---|
| `web_unsupported` | A crate or feature cannot run in a browser; the edge audit names the dependency chain. |
| `web_asset_missing` | The requested path does not exist. |
| `web_asset_too_large` | The response would exceed the request's byte limit. |
| `web_asset_integrity` | The bytes failed verification. |
| `web_asset_offline` | Offline and not cached. |
| `web_asset_denied` | The path is not allowed (traversal, scheme, query, origin). |
| `web_storage_quota` | The origin's quota refused the write; the previous save is kept. |
| `web_storage_unavailable` | No persistent store (private mode, API absent); play continues unsaved. |
| `web_storage_corrupt` | A stored save failed its checksum. |
| `web_storage_invalid_slot` | The save slot id is invalid. |

## Browser dependency graph

`regia_web_game::edges` audits the wasm32 dependency graph (`cargo tree --target wasm32-unknown-unknown`) and refuses
the editor and cooking pipeline, dynamic library loading, blocking sockets, file watchers and memory maps, the native
launcher, crash, Steam, XR and agent-server crates, and native C/assembly build chains. Each finding reads
`` web_unsupported: `<crate>` (<kind>) reached via <root> -> ... -> <crate> ``. The test
`web_runtime_has_no_native_edges` keeps the host's graph clean.

Two runtime notes for anything that joins the browser graph:

- read time through `regia_core::clock::Instant` (the standard `Instant` natively, `performance.now()` in a
  browser); `std::time::Instant::now` panics on wasm32;
- never call `App::pace_frame` or `sleep_until` from a browser host: the browser paces frames.

## Checking it in a browser

```sh
cargo build --target wasm32-unknown-unknown -p regia_web_game --lib --profile web-release
wasm-bindgen --target web --out-dir pkg target/wasm32-unknown-unknown/web-release/regia_web_game.wasm
REGIA_WEB_GAME_CHROME=/path/to/chrome-headless-shell REGIA_WEB_GAME_PKG=pkg \
  cargo test -p regia_web_game --test browser_web_game -- --ignored --nocapture
```

The test serves the module on loopback, runs the Rust self-test in the browser and checks its report: the
fixture ticked on real animation frames, a task progressed across frames, cancellation prevented installation, and
after teardown no frame callback or late completion ticked the game. Without its variables it fails; it never
skips silently. `wasm-bindgen` must be 0.2.129, the crate's pin.

Other browsers: set `REGIA_WEB_GAME_BROWSER` to `chromium` (the default: Chrome, Edge or the headless shell, via
`REGIA_WEB_GAME_CHROME`), `firefox` (headless, via `REGIA_WEB_GAME_FIREFOX`) or `safari` (macOS only: opens the
page in the background with `open -g -a Safari` in the logged-in user's profile; needs an unlocked desktop session).
The log prints the browser's user agent as `browser user agent:`.
# Browser games (agents)

Regia games in a web browser (spec 141, ADR-11301). This page grows with each browser-game phase. Today it covers
the **renderer selection** (ADR-11410): which graphics API and quality tier a browser game runs, which render passes
are off and what replaces them, the WebGL2 shader gate, the web material cook decision, and GPU loss recovery.

The browser host (`regia_web_game`) is described above, and the [browser agent bridge](#browser-agent-bridge)
below. The renderer produces these payloads through `regia_render::web_game`; a host implementing
`regia_web_bridge::facade::WebGameHost` can expose its backend, tier and disabled passes through
`web.capabilities`. The runtime host does not yet install this bridge; the browser checks use the probe host.

## Renderer selection

The game asks for WebGPU first. If the browser offers no WebGPU adapter, or one below what WebGL2 guarantees, a
fresh canvas is tried with WebGL2. Availability is probed; the browser's name or version is never consulted.

| Backend | Tier | What runs |
|---|---|---|
| `webgl2` | `low` | Forward raster, two fixed shadow cascades, everything else replaced by CPU or baked substitutes |
| `webgpu` | `standard` | Adds GPU culling, indirect draws, compute skinning and morphs, clustered lights, SSAO, HDR, MSAA, water simulation; GPU timestamps when the browser exposes them |
| `webgpu` (player opt-in) | `high` | Adds GPU particles, GPU procedural geometry, temporal reconstruction |

No browser tier runs visibility-buffer geometry, dynamic GI, paged shadows, sparse volumes, ray tracing,
order-independent transparency or virtual texture paging. Their substitutes are conventional LOD meshes, baked
lightmaps and probes, fixed cascades, analytic fog, sorted transparency and resident mip chains. Gameplay never
depends on a pass: skinning, morphs, particles and culling keep their simulation on the CPU when the GPU pass is off.

Tests force WebGL2 with `WebRenderRequest::forced_webgl2()` (one attempt, no fallback) and force downlevel limits on
a stronger device with `WebCapabilities::clamped_to_webgl2()`.

### Status payload (`WebRenderStatus`)

```json
{
  "requested_backend": "webgpu",
  "backend": "webgl2",
  "forced_backend": false,
  "tier": "low",
  "enabled_passes": ["forward_raster", "shadow_cascades"],
  "disabled_passes": [
    { "pass": "gpu_culling", "reason": "above_tier", "missing": [], "fallback": "cpu_culling" },
    { "pass": "ray_tracing", "reason": "not_on_web", "missing": [], "fallback": "baked_lightmaps_probes" }
  ],
  "shader_variants": ["web_low_forward.wgsl:fs_opaque", "web_low_forward.wgsl:vs_skinned", "web_low_post.wgsl:fs_edge_aa"],
  "msaa_samples": 1,
  "shadow_cascades": 2,
  "max_lights": 16,
  "uniform_palette_joints": 64,
  "residency_budget_bytes": 268435456
}
```

`reason` is `requirement_missing` (the device lacks a capability listed in `missing`), `above_tier` (the selected
tier does not run the pass) or `not_on_web` (no browser tier runs it). Requested and actual backend are both
reported, so a check can tell a WebGPU request that fell back to WebGL2 from a forced WebGL2 run.

## WebGL2 shader gate

Every Low-tier shader (`web_low_forward.wgsl`, `web_low_post.wgsl`) is checked entry point by entry point: no
compute stage, storage buffers, storage textures, workgroup memory, immediates, binding arrays, cube arrays or ray
queries; uniform blocks within the device's binding limit (16 KiB on WebGL2); bind groups and per-stage counts
within the limits; and each entry translates to GLSL ES 3.00 the way wgpu's WebGL2 backend translates it. Draws are
checked the same way against the probed device (WebGL2 vertex strides are limited to 255 bytes).

Violation kinds: `parse`, `validation`, `compute_entry`, `storage_buffer`, `storage_texture`, `workgroup_memory`,
`binding_array`, `cube_array`, `ray_query`, `immediate`, `uniform_too_large`, `uniform_size_unknown`,
`too_many_bind_groups`, `too_many_uniform_buffers`, `too_many_sampled_textures`, `glsl_translation`,
`indirect_draw`, `unsupported_target`, `unsupported_sample_count`, `vertex_stride_too_large`,
`too_many_vertex_attributes`.

## Web material cook decision

For each material and tier, every declared semantic is `preserved`, `baked` (a cook or CPU step that keeps its
meaning: a skin over 64 joints split into palettes, CPU morph blending, resident mips, the forward water material,
sorted transparency) or `approximated` (only for semantics the material marks optional: transmission without
refraction or parallax as normal map only on Low, or `dropped (optional)` for semantics the Low shader does not run,
such as clear coat, sheen, anisotropy, subsurface and iridescence).
An essential semantic that cannot be preserved or baked fails the web cook, naming the asset:

```text
web_material_unsupported: material mat/lens_puzzle_glass cannot be cooked for the low web tier:
transmission (essential): the Low tier has no scene-color copy to refract; storage_driven (essential): reads
GPU-written storage buffers, which WebGL2 does not have
```

The renderer never draws an arbitrary default material in place of a refused one.

## Skinned meshes on the Low tier

A Low-tier skinned draw reads at most 64 joints from a uniform palette. The web cook splits a skin with more joints
into submeshes of at most 64 joints each (`split_skin_palettes`): shared vertices are duplicated, joint indices are
rewritten to palette slots and weights are unchanged, so every vertex skins to exactly the same position. Both the GPU
`blend_skin` shader helper (used by `vs_skinned`, `vs_shadow_skinned` and `vs_shadow_skinned_masked`) and `cpu_skin_positions` normalize positive
weights by their sum and keep the bind pose when the weight sum is zero or a positive-weight joint is out of range.
Meshes that cannot use a palette are skinned on the CPU (`cpu_skin_positions`). Codes: `skin_palette_bad_mesh` (the index
or vertex arrays are inconsistent), `skin_palette_triangle_too_wide` (one triangle alone needs more joints than a
palette holds).

## Culling, draw order and particles on the Low tier

WebGL2 has no compute or indirect draws, so the Low tier culls and orders on the CPU (`build_low_draw_list`): each
draw's bounding sphere is tested against the view frustum and its cull distance; opaque draws come first, then
alpha-tested ones, grouped by pipeline and front to back; transparent and water draws follow back to front. A draw
whose bounds are not finite is never culled; `LowDrawList::unbounded` counts it so the content bug is visible.

Particles run on the CPU in a capped pool (`LowParticlePool`) with the same integration step as the GPU particle
kernel, so gameplay that reads a particle's position or its death sees the same values. A full pool overwrites its
oldest particle; `LowParticleStats` keeps exact counts of `spawned`, `overwritten`, `died` and `refused` (a lifetime
that is not positive and finite), so the cap reduces only visual density, never the event count.

The browser host creates the Low tier's eleven pipelines with `LowPipelines::new`, which gates every pipeline's
layout against the probed device first and creates nothing when one is refused (`web_low_pipeline_refused`).
`LowPipelineKind::for_draw` maps a draw-list entry to its pipeline; a skinned mesh that is not opaque is skinned on
the CPU and drawn with the static pipeline of its class.

## Recording a Low frame

`LowFrame` owns a Low view's frame uniforms, its two-cascade shadow atlas, its depth and scene images and the
default material maps; `LowFrame::record` draws one `LowView` (frame block, candidate draws, target, clear color,
post) into the caller's encoder and returns `LowFrameStats`:

| Counter | Meaning |
|---|---|
| `shadows` | The sun's cascades are on (`cascade_params.y > 0`), so the shadow pass ran |
| `shadow_draws` | Casters recorded per cascade (opaque, alpha-tested, palette-skinned opaque and palette-skinned alpha-tested draws with `casts_shadow`, culled per cascade; alpha-tested casters apply their cutoff, so a cut-out card casts only its kept texels; skinned casters cast in their skinned pose) |
| `shadow_palette_refused` | Palette-skinned casters skipped because no shadow pipeline existed for their class (retained for schema stability; `0` now that both opaque and alpha-tested palette casters cast shadows) |
| `opaque_draws`, `blended_draws`, `instances` | What the forward pass recorded |
| `frustum_culled`, `distance_culled`, `unbounded` | From the CPU draw list |
| `palette_refused` | Non-opaque draws skipped because they carried a palette; such a draw is never drawn in the bind pose |
| `post` | `Copy` or `EdgeAa` when a post pass wrote the target, else none |

`LowFrameStats` serializes with these names as JSON keys and `post` as `"copy"`, `"edge_aa"` or `null`. A
non-zero `palette_refused` or `unbounded` is a content bug worth reporting. Submit the encoder before the next
`record`: the uniforms take effect at submit. The target must be in the pipelines' color format
(`LowPipelines::color_format`) with `RENDER_ATTACHMENT`; otherwise nothing is recorded and the error code says why.

## GPU loss and recovery

A WebGPU device loss or a WebGL `webglcontextlost` stops frame submission and cancels outstanding GPU work.
Recovery rebuilds every resource of the current scene from verified CPU or cached assets before switching to it; if
that fails the renderer stays lost with nothing half-installed and can retry. A committed recovery always requests a
new frame and reports whether a frame was pending when the loss hit. Replacing the scene builds the new resources
first: a refused replacement keeps the prior scene drawing.

The browser host connects both loss sources to one flag: wgpu's device-lost callback (`install_loss_flag`) and the
canvas's `webglcontextlost` listener (`DeviceLossFlag::signal_lost`). The frame loop polls it with
`WebGpuRecovery::observe` once per frame; a device destroyed on purpose is not a loss. When recovering a polled flag,
call `WebGpuRecovery::recover_with_flag`: on a committed rebuild it clears `DeviceLossFlag` so the next frame's
`observe` stays `Running` instead of re-entering `on_loss` (a failed rebuild leaves the flag set so recovery can be
retried).

## Error codes

| Code | Meaning |
|---|---|
| `web_no_gpu` | Neither WebGPU nor WebGL2 produced a usable device; the message lists each attempt |
| `web_below_webgl2_floor` | The device reports a limit below what WebGL2 guarantees (named in the message) |
| `web_backend_mismatch` | A forced backend request received a device of the other API |
| `web_material_unsupported` | The web cook refused a material: asset id, tier and each essential semantic with its reason |
| `web_recovery_failed` | Rebuilding after a loss failed; still lost, retry allowed |
| `web_scene_replace_refused` | The replacement scene's resources failed to build; the prior scene is kept |
| `web_device_lost` | A scene replacement was asked for while the device is lost |
| `web_not_lost` | Recovery was asked for while the device is running |
| `web_low_pipeline_refused` | A Low pipeline's layout (groups, strides, attributes, targets) fails the WebGL2 draw gate for the probed device; nothing was created |
| `web_low_frame_target_format` | The frame target's format is not the Low pipelines' color format; nothing was recorded |
| `web_low_frame_target_usage` | The frame target lacks `RENDER_ATTACHMENT`; nothing was recorded |
| `web_low_frame_target_empty` | The frame target has a zero width or height; nothing was recorded |
| `skin_palette_bad_mesh` | A skin's index, joint or weight arrays are inconsistent |
| `skin_palette_triangle_too_wide` | One triangle needs more joints than a Low-tier palette holds |

## Verify

```sh
cargo test -p regia_render --lib web_game
cargo test -p regia_render --lib shader_sources
# Native GL stand-in (software Mesa GL; never the vendor driver):
__EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json LIBGL_ALWAYS_SOFTWARE=1 \
  cargo test -p regia_render --test web_low_pipelines
__EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json LIBGL_ALWAYS_SOFTWARE=1 \
  cargo test -p regia_render --test web_low_frame
```

The browser half (the optimized package rendering on WebGPU and forced WebGL2 in headless Chrome and Firefox, every
Low pipeline created on a real WebGL2 context, and a real context/device loss) runs once the browser host and
package phases land.

## Threads

ADR-11413 (plan W07, spec 141 § 4). The crate `regia_web_jobs` holds the worker-job seam: bounded
data jobs with ordered completion and cancellation, and the choice between the two wasm artifacts.
No ECS, Bevy or renderer type crosses it.

### Two artifacts, one choice

A browser game ships `single/` and `threaded/`. Before the game initializes, the loader probes the
page and picks `threaded` only when all three hold:

1. the page is cross-origin isolated (`self.crossOriginIsolated`: the entry response sent
   `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`),
2. a shared `WebAssembly.Memory` constructs and its buffer is a `SharedArrayBuffer`,
3. `Worker` exists.

Otherwise it loads `single`, with the first failing condition as the reason. When `threaded` starts
but a worker fails to bootstrap, the threaded instance is torn down and `single` starts exactly once.
The game initializes once either way; a second initialization, or a fallback after the threaded
variant committed, is refused.

Workers: `min(4, max(1, hardwareConcurrency - 1))`; an absent, fractional or non-positive value uses one.

### What workers run

Only pure data jobs (`regia_web_jobs::JobFn`: bytes in, bytes out, plus a cancel flag): decode,
decompression, mesh or navigation preparation. Results install on the game thread in submission
order, so the simulation is the same on both artifacts. A job cancelled before installation never
installs, even when a worker already finished it. The main thread never calls `Atomics.wait`: it
reads job state with atomic loads and a non-blocking lock, and a held lock defers the install to the
next frame (`contended_takes` counts these).

### Status (`web.threads_status`)

`regia_web_jobs::ThreadsStatus`, as JSON:

```json
{
  "variant": "threaded",
  "fallback": null,
  "capabilities": {
    "cross_origin_isolated": true,
    "shared_memory": true,
    "workers": true,
    "hardware_concurrency": 8.0
  },
  "workers": 4,
  "jobs": { "submitted": 76, "installed": 70, "cancelled_dropped": 6, "contended_takes": 0, "in_flight": 0 }
}
```

`variant` is `single` or `threaded`; `fallback` is `null` on threaded, otherwise `not_isolated`,
`shared_memory_blocked`, `workers_unavailable` or `worker_bootstrap_failed`. On `web.capabilities`
the same facts appear as `cross_origin_isolated`, `shared_memory` and `workers`
(`{"mode": "worker_pool", "workers": n}` on threaded, `{"mode": "single_thread"}` on single).

The method is registered by the browser agent phase; until then a host reads the struct directly.

### Hosting

Serve the game's entry document with both isolation headers to get `threaded`. Every
cross-origin resource the page loads must then allow embedding (CORP or CORS). Without the headers
the game still runs, on `single`. A host that strips the headers, or embeds the game in a page
that is not isolated, lands on `single`.

### Building

`cargo run -p regia_web_jobs --example web_threads_recipe -- <out>` prints both artifacts' build
steps as a shell script. They share one target dir and use separate profiles (`web-release`,
`web-release-threaded`). The threaded build rebuilds `std` with atomics on the pinned toolchain
(`RUSTC_BOOTSTRAP=1 -Zbuild-std=std,panic_abort`). That step waits for the owner's review
(ADR-11413 decision 6), so shipping packages stay single-only until then.

### Error codes

| Code | When |
|---|---|
| `web_threads_not_isolated` | Single chosen: the page is not cross-origin isolated |
| `web_threads_shared_memory_blocked` | Single chosen: isolated, but shared memory did not construct |
| `web_threads_workers_unavailable` | Single chosen: no `Worker` |
| `web_threads_worker_bootstrap_failed` | Threaded torn down: a worker failed to start; single started once |
| `web_job_queue_full` | Submit refused: the in-flight job bound is reached |
| `web_job_input_too_large` | Submit refused: the job's input passes the byte bound |
| `web_job_queue_shut_down` | Submit refused: the queue is shutting down |
| `web_job_cancelled` | The job saw its cancel flag and stopped (a cancelled job never installs) |
| `web_job_invalid` | The job's input was malformed |
| `web_job_too_large` | The job's output would pass its bound |
| `web_job_faulted` | The job panicked (native) or trapped its worker (browser); that worker retired, later jobs still install in order |

### Checks

- `cargo test -p regia_web_jobs` (queue, variant state machine, recipe, artifact reader, fixture;
  `tests/threads.rs` runs the same fixture over OS threads).
- `tests/browser_threads.rs` (`--ignored`): the four W07 checks in a real browser against the
  optimized artifacts. They are real workers, the fallback without headers / with blocked shared
  memory / with a failed worker bootstrap, the same state as single for two seeds, and artifact
  validation; plus a job that traps its worker (later jobs still install) and a shutdown while the
  workers still bootstrap (it waits for every worker). Set `REGIA_WEB_THREADS_ARTIFACTS`, `REGIA_WEB_THREADS_CARGO_TARGET`,
  `REGIA_WEB_CHROME` and optionally `REGIA_WEB_BROWSER_KIND` (`chrome-headless-shell`, `chrome`,
  `firefox`, `webdriver`). They fail, never skip, when one is missing.
- Safari (and any browser with a W3C WebDriver server): set `REGIA_WEB_BROWSER_KIND=webdriver` and
  point `REGIA_WEB_CHROME` at the driver (`/usr/bin/safaridriver`, `geckodriver`, `chromedriver`, `msedgedriver`).
  The check starts the driver on a free loopback port and opens one session per page load with the
  capabilities in `REGIA_WEB_WEBDRIVER_CAPS` (JSON, default `{"browserName":"safari"}`). Safari
  needs remote automation enabled once (`safaridriver --enable`, an administrator step); until then
  the session is refused and the check fails with the driver's message.

## Browser games (agents)

Browser games are an additional Regia game target (spec 141, ADR-11301). This page collects the
agent-facing behavior of the browser game build; sections are added by the lanes that implement
each part. Nothing here declares browser support shipped.

## Audio and input

ADR-11330 (plan W05). The rules are platform-neutral Rust and tested on every platform; the wasm32
glue only feeds them what the page reports.

### Audio starts locked

A browser output starts suspended. `regia_audio::AudioUnlockStatus` (a resource, serializable) is
the state an agent or the runtime UI reads:

| Field | Meaning |
|---|---|
| `backend` | `"web"` in a browser, `"native"` elsewhere (never locked) |
| `audio_locked` | One-shots are held and the enable-sound control is offered |
| `phase` | `locked`, `resuming`, `running`, `denied` or `hidden` |
| `resume_attempts`, `denials` | Resume requests and refusals |
| `synthetic_refusals` | Script- or agent-made events refused as activation |
| `stale_results` | Settled resume results for a superseded attempt (ignored) |
| `interruptions` | Running → suspended by the browser while visible (relocks) |
| `sample_rate_hz` | The browser's `AudioContext.sampleRate` |
| `held_one_shots`, `discarded_one_shots` | The one-shot hold's size and drops |

Only a trusted key or pointer press (`Event.isTrusted`) unlocks. **Agent protocol input,
`dispatchEvent` and devtools `Runtime.evaluate` clicks are synthetic and can never unlock audio**;
a trusted-input proof is a separate devtools/WebDriver input action and is recorded as such
(spec 141 § 10). While locked, `Audio::drain` holds one-shots, bounded by
`OneShotHoldBounds` (32 waiting, 12 drain frames old, 8 started on unlock by default); stale ones
are discarded and counted, so unlocking never plays a burst. A hidden page suspends; a page shown
again resumes on its own only if the player enabled sound before.

Hosts add `regia_audio::web::WebAudioUnlockPlugin` after `AudioPlugin`; with
`button_parent_id` set it creates an accessible `<button class="regia-enable-sound">` whose
`data-regia-audio-phase` attribute mirrors `phase` (an agent can wait for `running` there). A game
drawing its own control calls `WebAudioUnlocker::activate` from its trusted event handler.

### Input

`regia_input::WebInputStatus` (resource, serializable on wasm) reports `focused`, `visible`,
`pointer_lock` (`unlocked`, `requested`, `locked`, `paused`), `pause_ui`, `releases`,
`synthetic_refusals`, `lock_errors` and `unknown_gamepads`.

- Canvas blur, pointer-lock loss and a hidden page release every held key, button and touch and
  drop relative motion. Relative mouse motion counts only while the canvas holds the lock.
- Escape out of pointer lock shows the pause UI (`paused`); the lock comes back only from the pause
  UI's resume control with a trusted gesture (`regia_input::web::resume_pointer_lock_in_event`),
  never automatically. Synthetic requests are refused.
- Browser shortcuts (reload, address bar, fullscreen, devtools, tab and window keys, print,
  history, Alt+F4) and IME composition keystrokes never reach game actions (`route_key`); the
  browser keeps their default. Only captured game gestures on the canvas suppress page scrolling.
- Gamepads: the W3C standard layout maps directly (Gamepad API Y is flipped to Regia's
  up-positive). A pad with an unknown layout connects with no input and appears in
  `unknown_gamepads`; the game's remap screen calls `WebGamepads::start_remap(id, slot)` and the
  next deliberate button or stick motion is assigned. A hidden page reads neutral values with the
  same device id; a disconnect releases everything.

No new agent method or error code is registered by this section. The `web.lifecycle_status`
method (audio/input locks) and the `web_audio_locked` error belong to the browser agent change.

Checks: `cargo test -p regia_audio --lib web_unlock`, `cargo test -p regia_audio --test
web_audio_trusted_unlock`, `cargo test -p regia_input --lib web_input`, `cargo test -p regia_input
--test web_input_focus_lock_cancel`, and warnings-denied wasm32 check/clippy for both crates.

Real-browser checks (`cargo test -p regia_audio --test browser_audio_input`, with the
`browser_audio_input` example built for wasm32 and passed through wasm-bindgen; set
`REGIA_WEB_AUDIO_INPUT_DIST`, `REGIA_HEADLESS_CHROME` and `REGIA_WEB_GAMES_REQUIRE_BROWSER=1`):

- the synthetic run proves refusals, the hold bounds, the enable-sound button, reserved-key routing,
  injected Gamepad API mapping/neutral/disconnect and the mixer using the browser's sample rate;
- the trusted run starts Chrome with `--autoplay-policy=document-user-activation-required` and clicks the
  enable-sound button through the DevTools protocol (`Input.dispatchMouseEvent`, a trusted input
  action, unlike `Runtime.evaluate`). The page captures the mixer's actual output with an analyser
  tap in front of the context destination (no microphone permission, no shared memory), waits for
  the tone to end, then forces an interruption, checks that the captured output stays silent while
  interrupted, and checks that a second trusted click restores output while releasing at most
  `max_release` held one-shots.

Both runs are a headless browser on a server: audible output on real speakers and Safari/Edge
behavior still need a headed run on the Mac or the Windows host.

## Browser games (agents)

How an agent builds, checks and serves a Regia game for web browsers (spec 141, ADR-11301).
Runtime bring-up lives on [Browser games bring-up](web-games-bringup.md); this page grows a
section per phase.

## Packaging

`regia package --target web` (or the same command with `--platform web`) builds the game's wasm
cdylib and writes a static folder (ADR-11454). Both selectors are one flag: giving `--target`
and `--platform` together, or a Rust triple such as `--target wasm32-unknown-unknown`, is a
command-line error and nothing is written.

```sh
# Shipping: web-release build, wasm-bindgen, pinned wasm-opt, Brotli + gzip encodings, budgets.
regia package --target web --profile shipping --project my_game --out dist/web --json
# Development: cargo dev profile; the optimizer may be skipped, and the manifest says so.
regia package --target web --project my_game --skip-wasm-opt
```

The game crate needs `[lib] crate-type = ["cdylib", "rlib"]` and a wasm-bindgen export
`start_web(canvas, backend, frames)` (see `samples/hello_window/src/web.rs`). Tools come from
`PATH` or `REGIA_WASM_BINDGEN` (must equal the workspace's locked wasm-bindgen),
`REGIA_WASM_OPT` (Binaryen `version_133`, required for shipping and for development unless
`--skip-wasm-opt`) and `REGIA_BROTLI` (required for shipping).

What a package holds and what its manifest records: [`docs/formats/web-package.md`](../../docs/formats/web-package.md).
Read `regia-web-package.json` for `build_id`, variants, every file's size, encodings and BLAKE3,
and `budgets.measures` (`within_limit` per item and variant). `host/size-report.txt` is the
same table for people.

### Order of checks

Every refusal leaves an existing output folder byte-identical: the package is staged beside
the output and replaces it only after all checks passed, and only when the output is a previous
browser package (anything else is refused with `web_output_exists`).

1. Arguments: `--server` (`server_platform_unsupported`), native options
   (`web_option_unsupported`), named profiles (`web_profile_unsupported`), `--skip-wasm-opt` on
   shipping (`web_optimizer_required`).
2. Project: `[web]` in `Regia.toml` (`web_config_invalid`), source assets without `[web.page]`
   (`web_assets_unsupported`), the page scene's cooked files ([Page packs](web-page-pack.md)), the cdylib
   target (`web_cdylib_missing`).
3. Tools: wasm-bindgen version (`web_bindgen_version`), optimizer present and pinned
   (`web_optimizer_missing`, `web_optimizer_version`), Brotli for shipping (`web_brotli_missing`).
4. Dependencies: a native-only crate or feature reachable in the wasm graph is refused with its
   chain, before compiling (`web_dependency_unsupported: game -> regia -> regia_net`).
5. After the build: the optimized module and glue (`web_resource_invalid`: symbol or debug
   sections, an agent-bridge marker, shared memory, a missing `start_web`), the header recipe
   against every file (`web_headers_invalid`), budgets (`web_budget_exceeded`) and the staged
   files against the manifest (`web_package_integrity`).

### Budgets

Defaults follow spec 141 § 2.2 and are checked per variant (a client downloads one). Raise one
explicitly in `Regia.toml`; the override is printed in the size report and recorded in the
manifest's `budgets.limits[].source`:

```toml
[web]
endpoints = ["wss://relay.example.com:4433"]

[web.budgets]
first_playable_mib = 40
```

Keys: `startup_wasm_mib`, `first_playable_mib`, `complete_content_mib`, `initial_memory_mib`,
`maximum_memory_mib`. The 8 KiB bootstrap limit cannot be raised.

For the default values and the other limits of a browser build, see
[Browser build budgets](../user-guide/web-budgets.md).

### Hosting

Serve over HTTPS (localhost is fine for tests). `host/_headers` and `host/nginx.conf` give the
headers: `application/wasm` for `.wasm`, the original type plus `Content-Encoding` and
`Vary: Accept-Encoding` for the `.br`/`.gz` copies, `no-cache` for unhashed files and
`immutable` only under `packs/`. Open `host/diagnostics.html` on the real host to see what it
sends and whether the page is cross-origin isolated. The threaded variant and its
COOP/COEP headers arrive with the threads phase (W07); until then the manifest records
`threaded` as absent and the bootstrap loads `single`. A package with a scene (`[web.page]`) sends the
isolation headers already: [Page packs](web-page-pack.md#serve-it).

### Error codes

| Code | Meaning |
|---|---|
| `web_profile_unsupported` | only `--profile dev` and `--profile shipping` package for the web |
| `web_format_unsupported` | only `--format dir` |
| `web_option_unsupported` | a native-only option, or `--skip-wasm-opt` on another platform |
| `web_optimizer_required` | `--skip-wasm-opt` with `--profile shipping` |
| `web_output_exists` | the output exists and is not a browser package |
| `web_assets_unsupported` | the project has source assets and no `[web.page]` that names cooked files |
| `web_config_invalid` | `[web]` in `Regia.toml` has an unknown key, a zero/oversized budget, a non-origin endpoint or a bad `[web.page]` |
| `web_page_pack_missing`, `web_page_scene_missing`, `web_page_invalid` | a page pack's cooked file, scene or startup item is missing or unreadable ([Page packs](web-page-pack.md#error-codes)) |
| `web_cdylib_missing` | no `cdylib` library target, or cargo produced no wasm |
| `web_bindgen_version` | wasm-bindgen differs from the workspace lock |
| `web_optimizer_missing` | no `wasm-opt` found |
| `web_optimizer_version` | `wasm-opt` is not the pinned release |
| `web_browser_missing` | no usable Chromium startup validator |
| `web_browser_failed` | the staged browser entry did not start; prior output is preserved |
| `web_brotli_missing` | shipping needs a Brotli encoder |
| `web_rustflags_invalid` | `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` is not valid UTF-8 |
| `web_dependency_unsupported` | a native-only crate or feature in the wasm graph (chain shown) |
| `web_wasm_invalid` | the module could not be read |
| `web_resource_invalid` | symbols/debug info, an agent-bridge marker, shared memory or no `start_web` |
| `web_headers_invalid` | the header recipe mis-types or mis-encodes a shipped file |
| `web_budget_exceeded` | a measure is over its hard limit (all are listed) |
| `web_package_integrity` | a staged file differs from the manifest |
| `web_manifest_invalid`, `web_package_newer` | a manifest that cannot be read, or is newer than this engine |
| `web_staging_failed`, `web_publish_failed` | file system errors while staging or swapping in |

The final game cdylib is linked with `--max-memory` from `maximum_memory_mib`
(512 MiB by default, at most wasm32's 4 GiB address space) and compiled with the
ADR-10354 path remaps (`/builder`, `/cargo`, `/regia`, `/target`) on `cargo rustc --`
(ADR-11666). Shipping builds remap every dependency crate too: through
`target.wasm32-unknown-unknown.rustflags` when the environment sets no rustflags, or,
when `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` is set (cargo then ignores config
rustflags), by appending the remaps to those flags and passing them as
`CARGO_ENCODED_RUSTFLAGS` (ADR-11832). Build-host paths stay out of the wasm in
external game projects as well. The manifest's `toolchain.rustflags` records only the
packager's host-independent flags, never raw host `RUSTFLAGS`.

Shipping packaging starts the staged entry in headless Chromium before publishing.
Provide `REGIA_HEADLESS_CHROME` or `chromium` on `PATH`; the temporary browser profile
is discarded. `host/browser-smoke.txt` records the browser version and startup result.
The game can read its own manifest and page pack during this check.
This software startup check supplements the real fixture's 120-tick acceptance;
it does not establish hardware performance. A browser failure leaves the previous
package intact.

The dependency audit and cdylib build preserve the game's Cargo default features.
A required native-only default plugin is diagnosed with its dependency chain;
put platform-specific dependencies behind Cargo target conditions rather than
relying on packaging to omit gameplay features.

Startup frames: until the browser lays out the canvas, the window reports a zero size, and the
first frames present nothing. The browser clear surface counts them as `awaiting_layout` (not
`skipped`) in `WebSurfaceStats`, and the hello_window probe's frame counters end with
`awaiting_layout=<n>` (its `ok:` report then adds `max_error=<n>` and the audio clock fields
`audio_frames=<n>,audio_rate=<hz>`). A passing probe has 120 presents, 0 skipped and
`frame_count == 120 + awaiting_layout`. Game code that reads the window size on its first frame
must handle (0, 0) on the web.

### Not yet

The asset closure and packs (W04), the threaded variant (W07) and the browser agent methods
(`web.package_status`, W09) are later phases; the manifest already has their fields (`packs`,
`eager_pack`/`lazy_pack` roles, the `threaded` variant).

## Browser agent bridge

Drive a Regia game running in a web browser with the agent protocol you already use
(`docs/specs/141-web-games.md` § 10, ADR-11328). The game page never opens a socket and there is
no MCP server in the browser: a native adapter attaches to the browser's devtools endpoint and
forwards each request to a development-only facade, `window.regiaAgent`, inside the page.

```text
agent ── JSON-RPC ──► WebBridge (native, regia_web_bridge::devtools)
                         │  Chromium: CDP Runtime.evaluate (awaitPromise)
                         │  Firefox / Safari: WebDriver Execute Async Script
                         ▼
             window.regiaAgent.call(frame)   (Rust wasm facade, development packages only)
```

Status: the adapter, the facade core, the transports and the shipping audit are in
`regia_web_bridge`; `regia_agent::web_bridge` serves them behind the usual agent endpoint and
`regia agent web-bridge` runs that from the command line. The browser game host that implements
`WebGameHost` and installs the facade in a development package comes with the browser runtime lanes
(spec 141 plan W09).

### From the command line

```sh
regia agent web-bridge --cdp http://127.0.0.1:9222 \
    --page-url http://127.0.0.1:8080/index.html --origin http://127.0.0.1:8080 [--frame game] \
    [--permissions read,play] [--project DIR]
regia agent web-bridge --webdriver http://127.0.0.1:4444 --browser firefox \
    --page-url http://127.0.0.1:8080/index.html --origin http://127.0.0.1:8080
```

It attaches to the page, then advertises an agent endpoint in the project's `.regia/agent/` exactly
as a running game does, so `regia agent call web.capabilities` and `regia mcp --attach` reach the
browser page. Ctrl-C or SIGTERM (Windows: Ctrl+C, Ctrl+Break, closing the console) stops it
cleanly: it withdraws the advertised endpoint and ends the WebDriver session it opened (on Unix a second
signal ends it at once, without that clean-up). A call already in flight is answered or reaches its
deadline first (see [Request ids, deadlines and cancellation](#request-ids-deadlines-and-cancellation)). Both transports wait up to `--wait-secs` (default 60) for the page
to install its facade; a page without one (a shipping package) is refused.

### Attaching

1. Serve a **development** host that implements `regia_web_bridge::facade::WebGameHost` and installs the
   facade. The probe host does this; `regia_web_game` and its development packager are not yet wired to it.
   A shipping package must have no facade; see [Shipping packages](#shipping-packages).
2. Start the browser with its devtools endpoint on a loopback port: Chromium
   `--remote-debugging-port=9222`, or a WebDriver server (`geckodriver --port 4444`,
   `safaridriver --port 4444`).
3. Build a policy and attach:

<!-- ignore-reason: regia_web_bridge is not a book-snippet crate and attaching connects to a live browser devtools port; the API is compiled by crates/regia_web_bridge/tests/web_agent_browser.rs -->
```rust,ignore
use regia_web_bridge::devtools::{WebBridge, cdp::{CdpTransport, PageSelector}};
use regia_web_bridge::{BridgePermission, BridgePolicy, BridgeToken, FrameSelector, OriginAllowlist};

let policy = BridgePolicy {
    token: BridgeToken::generate(),                 // fresh per run, never written anywhere
    origins: OriginAllowlist::new(["http://127.0.0.1:8080"])?,
    frame: FrameSelector::Top,
    permissions: [BridgePermission::Read, BridgePermission::Play].into(),
};
let transport = CdpTransport::connect(
    "http://127.0.0.1:9222",
    &PageSelector::Url("http://127.0.0.1:8080/index.html".into()),
    &FrameSelector::Top,
)?;
let mut bridge = WebBridge::attach(policy, transport)?;
let hello = bridge.route(&serde_json::json!({
    "jsonrpc": "2.0", "id": 1, "method": "agent.hello", "params": {}
}));
```

`PageSelector` picks **exactly one** page target (by devtools target id, or by exact URL); two tabs
on the same URL are refused (`target_not_found`). `FrameSelector` is `Top`, `Id { id }` (a CDP frame
id) or `Name { name }` (the `name` attribute of the frame's `<iframe>`, as CDP reports it; WebDriver
selects frames this way, and reads the names from the parent's frame elements, so a cross-origin
frame is found and then refused by the allowlist rather than hidden). For WebDriver use
`WebDriverTransport::new_session(base, "firefox", url, &frame)`,
`WebDriverTransport::new_session_with_capabilities(base, &always_match, url, &frame)` for vendor
options (`goog:chromeOptions`, `moz:firefoxOptions`), or `WebDriverTransport::attach(base, session,
&frame)`; then `wait_for_facade(timeout)` as with CDP.

Attach checks the selected frame's origin against the allowlist, then sends the run's token to the
facade in one devtools evaluation, stamped with the verified origin and frame label. The facade
compares both with its own before it binds, so an attach aimed at the wrong frame or origin is
refused and leaves the page free. The facade accepts the first token only; reload the page to bind it
to another run.

### Methods

The bridge reaches these methods, with the native names, parameters and result shapes:

| Method | Permission | Notes in a browser |
|---|---|---|
| `agent.hello` | read | `platform: "web"`, `bridge: "regia-web-bridge/1"`, `origin`, `frame`, `methods` (only those this page answers) |
| `agent.schema` | read | Schemas of the methods this page answers |
| `play.pause`, `play.resume` | play | |
| `play.step` | play | While paused, exactly `frames` game frames (1..=10000); answers on the frame it finishes. A step sent while another is pending runs after it. A cancelled step stops the game at once (the host's step budget drops to what the steps still pending need) |
| `play.inject_input` | play | Synthetic: the result has `trusted: false, user_activation: false` |
| `play.wait_until` | read | Checked every page frame. `timeout_frames` (page frames, 1..=10000) alone is a deterministic budget with no page-clock limit; `timeout_ms` (page clock, at most 120000) adds one; with neither the budget is 10000 ms. Out of budget it answers the native result `{ satisfied: false, frame, waited_frames, waited_ms, last_error, detail }`, not an error |
| `play.expect` | read | |
| `seeing.screenshot` | read | Targets `window` (the game view at canvas size), `offscreen`, `camera`; rendered into an explicit capture render target and read back (`capture: "render_target"`), never the presented canvas |
| `web.capabilities` | read | Backend (`webgpu`/`webgl2`), tier, disabled passes and why, `cross_origin_isolated`, shared memory, worker mode, audio state, input locks, storage backend, transports, unavailable features with their codes, `dev_bridge: true` |
| `web.package_status` | read | Package id, version, manifest content hash, verified files/bytes, cache state (`cold`, `warm`, `refetched`, `disabled`), integrity failures |
| `web.storage_status` | read | Save backend (`opfs`, `indexed_db`, `memory_only`), committed slots (name, generation, size; never contents), pending writes, quota and usage estimate (`null` when the browser does not say), persistence, last storage error |
| `web.lifecycle_status` | read | Visibility, suspend reason (`hidden`, `frozen`, `context_lost`, `game`), frames, fixed steps, context losses, audio state, `user_activation` (the browser's `hasBeenActive`; bridge input never sets it. Safari under safaridriver sets it by itself once an agent call has waited several frames, so there `true` does not prove a user gesture) |
| `web.network_status` | read | Transport (`web_transport`, `web_socket`), state, endpoint origin only, round trip, queue depth, byte counters, last transport error |

A `web.*` method exists only when the page's host reports that status: if the game has no network
subsystem, `web.network_status` is not in `agent.hello`'s `methods` and answers `method_not_found`.
No answer carries the bridge token, a URL query or a credential: the adapter replaces the token with
`<redacted>` anywhere in an answer or error, and when the page's `window.regiaAgent.call` throws (a
page script may have replaced it) the error is `web_devtools_failed` with a fixed message, never the
exception's text. A WebDriver error on a call (`javascript error`, `unexpected alert open`, ...) keeps
only its W3C name in `data.webdriver_error`; the driver's message, which repeats page text, is
withheld.

Every other method (`scene.*`, `editor.*`, `plugin.*`, `review.*`, ...) is refused before it leaves
the native side (`web_bridge_denied`, reason `method_not_bridged`).

### Request ids, deadlines and cancellation

The response `id` is always your request's `id`: the bridge wraps the request unchanged and numbers
its own calls separately. The adapter's deadline for a call is `params.timeout_ms` plus 5 s when you
send it (for `play.wait_until`, `timeout_ms` counts up to 120000, where its page-clock budget ends;
for `play.step` it is only your deadline, up to 24 h). Without it, a frame budget (`play.step`
`frames`, `play.wait_until` `timeout_frames`) gets as long as that many frames take at 30 Hz plus 5 s
(at least 30 s; 10000 frames get 338 s), and anything else 30 s.

Through the agent endpoint (`regia agent web-bridge`, `regia agent call`, `regia mcp --attach`) the
connection answers `F0006` once your request's own deadline passes: `params.timeout_ms` plus 5 s, or
30 s without it, counted from when the request arrived (time spent queued behind another call
counts). The adapter therefore stops waiting 2 s before that, so the cancel reaches the page while
you still wait. A step or wait longer than 28 s needs a `timeout_ms` that covers it: `play.step`
`frames: 10000` on a 60 Hz page takes about 167 s, so send `timeout_ms: 180000` or more. A request
with less than 2 s left is answered `web_request_cancelled` without being sent to the page.

Past the deadline the adapter sends a cancel frame: the page drops the call (a step stops counting,
and steps queued behind it no longer wait for its frames; a wait stops checking) and you get
`web_request_cancelled` with `data.seq`. A devtools failure after the page took a call (a dropped
socket, a driver error) also sends the cancel frame before it answers `web_devtools_failed`. A page
whose tab is hidden runs few or no frames, so steps and waits answer late; check
`web.lifecycle_status`.

Your deadline covers the whole call: the page-URL check made before every call, the wait for the
page, and the cancel frame. The adapter keeps a quarter of the time left (at most 5 s) for the
cancel, and the call frame carries a lease of the same total, counted from the page's first frame
after the call arrives: if the cancel cannot reach the page (the devtools link died), the page drops
the call itself once the lease runs out on its own clock, with the same effect as the cancel. A
`play.wait_until` whose budget (`timeout_ms`, or `timeout_frames` at 60 Hz) ends before your
deadline is not cut short for the cancel: the reserve comes out of the time past its budget, so
`play.wait_until` with `timeout_ms: 20000` through the agent endpoint answers `satisfied: false`
after 20 s. The cancel is tried twice. If both attempts fail while time is left, the error carries
`data.bridge_lost: true`, the bridge is lost, and `regia agent web-bridge` stops its endpoint and
exits with an error; attach again to go on. Running out of time for the cancel does not lose the
bridge: the call's lease ends it in the page.

### Trusted input

Bridge input is synthetic. It can move the game, but browsers do not count it as a user activation,
so it cannot unlock audio (`web_audio_locked`), pointer lock or permission prompts, and
`play.inject_input` says so (`trusted: false`). A browser test that needs a real activation calls the
transport's `trusted_click(x, y)` (CDP `Input.dispatchMouseEvent`, WebDriver pointer actions)
directly and records it as a trusted devtools action. No agent method reaches it.

### Shipping packages

A shipping package contains no facade, token or bridge loader. The facade's JavaScript export is the
crate feature `facade-js`, which no default enables. A packager can call
`regia_web_bridge::audit::audit_package(PackageProfile::Shipping, files)` to enforce this contract:
any wasm export starting `regia_web_bridge_`, or the strings `regia-web-bridge/1`, `regiaAgent` or
`regia_bridge_token` in a module's data or in the loader, page or manifest, fails the package.
A development package is declared explicitly (`PackageProfile::Development`). The current web packager
does not yet call this bridge audit; the bridge tests exercise it directly.

### Errors

Errors use the agent protocol's shape: `{ code, message, data: { code, hint, ... } }`.

| `data.code` | When |
|---|---|
| `web_bridge_denied` | The bridge refused the call; `data.reason` says why (below) |
| `web_unsupported` | The feature or screenshot target is not available in this browser or build; a bridge envelope of another version |
| `web_headers_missing` | The page lacks the cross-origin isolation headers a feature needs |
| `web_worker_failed` | A worker failed to start or died |
| `web_asset_integrity` | A fetched asset failed its integrity check |
| `web_audio_locked` | Audio still waits for a real user activation |
| `web_storage_quota` | Browser storage refused a write for quota |
| `web_transport_unavailable` | No WebTransport or WebSocket is available |
| `web_lockstep_unverified` | Lockstep was asked for but the browser/native arithmetic profile is unproven |
| `web_request_cancelled` | The call outlived its deadline (or the bridge closed) and the page dropped it |
| `web_devtools_failed` | The devtools transport failed, the page threw, or the page has no facade (a shipping package) |
| `web_capture_failed` | The screenshot readback failed (lost context, security error) |
| `rate_limited` | 64 calls are already pending in the page; wait for some to answer |
| `method_not_found` | The page does not answer that method (a `web.*` status it does not report) |
| `F0002` | Bad parameters, or `play.step` on a running game |

`web_bridge_denied` reasons:

| `data.reason` | When |
|---|---|
| `token_missing` | The call carried no token |
| `token_mismatch` | The token is not this run's |
| `not_authorized` | The facade was never authorized |
| `token_already_set` | The page is bound to another run (reload it) |
| `origin_not_allowed` | The page's origin is not on the allowlist, it navigated away, or the call was stamped for another origin |
| `frame_mismatch` | The facade is in another frame than the one selected. A refused attach binds nothing: attach again with the right frame, no reload needed |
| `target_not_found` | No or several pages/frames match the selector |
| `not_loopback` | A devtools/WebDriver endpoint or listener is not on a loopback address |
| `permission` | The bridge lacks the method's permission (`data.permission`) |
| `method_not_bridged` | The method is not reachable through the bridge |

### Testing a browser game host

`regia_web_bridge::devtools::in_process::InProcessTransport` runs the facade in the test process
with a fixed 60 Hz page clock: implement `SteppedHost::run_frame` on your host and drive it through
`WebBridge` exactly as a browser run would, with no sleeps. It proves the logic, not a browser:
real-browser checks build with the `browser-tests` feature and fail (never skip) when their browser
or devtools endpoint is missing.
