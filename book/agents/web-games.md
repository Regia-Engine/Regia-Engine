# Web games (agents)

Regia games running in a browser. Spec: `docs/specs/141-web-games.md` (ADR-11301); this page covers the runtime
host of phase P0 (ADR-11334, plan row W01). The product viewer's player is a different thing:
[Web player](web-player.md).

**Status: W01 core proof.** The browser host runs a real ECS game plugin on the core ECS/app/platform graph.
Rendering, audio, assets, saves, the browser agent bridge and `regia package --target web` are later phases; nothing
here reports them as available. Sections for those phases are added by their lanes.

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

The browser host (`regia_web_game`), the `regia package --target web` command and the browser devtools bridge are
later phases. Until the bridge lands, the payloads below are produced by `regia_render::web_game` and checked by
its unit tests; the agent method that returns them (`web.render_status`) is wired by the web-agent phase.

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
`blend_skin` shader helper (used by `vs_skinned` and `vs_shadow_skinned`) and `cpu_skin_positions` normalize positive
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

The browser host creates the Low tier's ten pipelines with `LowPipelines::new`, which gates every pipeline's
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
| `shadow_draws` | Casters recorded per cascade (opaque, alpha-tested and palette-skinned opaque draws with `casts_shadow`, culled per cascade; alpha-tested casters apply their cutoff, so a cut-out card casts only its kept texels; skinned casters cast in their skinned pose) |
| `shadow_palette_refused` | Alpha-tested casters skipped because they carry a palette (no skinned masked shadow pipeline; CPU-skin a cut-out mesh that must cast) |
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
2. Project: source assets (`web_assets_unsupported`, until the assets phase), `[web]` in
   `Regia.toml` (`web_config_invalid`), the cdylib target (`web_cdylib_missing`).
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

### Hosting

Serve over HTTPS (localhost is fine for tests). `host/_headers` and `host/nginx.conf` give the
headers: `application/wasm` for `.wasm`, the original type plus `Content-Encoding` and
`Vary: Accept-Encoding` for the `.br`/`.gz` copies, `no-cache` for unhashed files and
`immutable` only under `packs/`. Open `host/diagnostics.html` on the real host to see what it
sends and whether the page is cross-origin isolated. The threaded variant and its
COOP/COEP headers arrive with the threads phase (W07); until then the manifest records
`threaded` as absent and the bootstrap loads `single`.

### Error codes

| Code | Meaning |
|---|---|
| `web_profile_unsupported` | only `--profile dev` and `--profile shipping` package for the web |
| `web_format_unsupported` | only `--format dir` |
| `web_option_unsupported` | a native-only option, or `--skip-wasm-opt` on another platform |
| `web_optimizer_required` | `--skip-wasm-opt` with `--profile shipping` |
| `web_output_exists` | the output exists and is not a browser package |
| `web_assets_unsupported` | the project has source assets (assets phase not landed) |
| `web_config_invalid` | `[web]` in `Regia.toml` has an unknown key, a zero/oversized budget or a non-origin endpoint |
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
