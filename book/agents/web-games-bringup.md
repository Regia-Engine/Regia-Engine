# Browser games bring-up

ADR-11302 is a foundation increment, not a playable browser release. The runtime
compile probe is `cargo check --target wasm32-unknown-unknown -p regia
--no-default-features --features client`. The product viewer is a separate target.

`regia_core::clock::Instant` uses `performance.now()` on wasm and the exact standard
library type on native platforms. App frame phases, automatic game time, profiler
spans and CPU timing use this seam. A timestamp belongs to one browser context;
never compare stamps from different workers. A browser host must yield to its
browser frame callbacks rather than call native pacing sleeps or a headless loop.

No native regia_agent method or protocol error code is introduced. Browser host
diagnostic codes are listed below; native frame timing telemetry/agent reports
retain their schema. Browser agent transport, screenshots,
`wait_until`/`expect`, capability reports and sample acceptance are still owed until
the full client can build and start in a browser. Native protocol tests do not prove
browser transport works. The work report records compile blockers and commands.

Foundation checks: `cargo test -p regia_core --lib platform::web`,
`cargo test -p regia_app --lib`, and warnings-denied wasm check/clippy/rustdoc for
`regia_core`, `regia_ecs` and `regia_app`. Exact timestamp conversion, arithmetic,
reversal and overflow checks have no wall-time budgets or sleeps.

The browser platform seam refuses synchronous clipboard and native file-manager
operations with `ServiceError::Unsupported`. `web_process_exit_unsupported` is the
exception raised if a native process-exit path is invoked on wasm; the browser host
must stop its own frame callbacks instead. Microphone access is denied without a
permission bridge. Default VFS mounts are empty until a fetch/storage host installs
browser sources. These are explicit bring-up limitations, not accepted game behavior.

## Browser foundation fixture

Build `cargo build -p regia_app --target wasm32-unknown-unknown --example browser_frames`,
then run matching `wasm-bindgen --target web --no-typescript --out-dir target/browser-foundation
 target/wasm32-unknown-unknown/debug/examples/browser_frames.wasm` (one shell line).
Set `REGIA_WEB_GAMES_FOUNDATION_DIST="$PWD/target/browser-foundation"`,
`REGIA_HEADLESS_CHROME` to a headless Chrome binary and
`REGIA_WEB_GAMES_REQUIRE_BROWSER=1`, then run
`cargo test -p regia_app --test browser_frames -- --nocapture`.
Without the required flag and artifact/browser variables the test reports that it did
not run; acceptance always sets the required flag. Each run has a unique browser
profile and a loopback server. A watchdog prevents a broken browser hanging CI; there
is no performance budget, sleep-based synchronization, GPU access or golden image.

The fixture requires exactly 120 frame/update/fixed counts, the borrowed-scope sum 6,
and cooperative task result 42. `bad_frame_count` refuses 0 or more than 10,000 frames.
It also initializes logging, whose browser sink uses console events without native
stderr worker threads or a standard-library wall clock. This checks real wasm/App
execution without claiming any renderer, audio, input, fetch or game acceptance.

Browser backend selection is tested independently with
`cargo test -p regia_render --lib backend_policy::tests`. The explicit `web` policy
opens WebGPU and WebGL2 and excludes native Vulkan/DX12/Metal. The native policies
remain unchanged. Enabling a backend is not a promise that the native renderer's
compute/storage requirements work on WebGL2. The wasm wgpu Send/Sync compatibility
feature applies only to single-thread, non-atomic builds; GPU handles must stay on
the browser thread. Audio startup/voice timing uses the same monotonic seam, while
actual audio unlock and output still require browser acceptance.

## hello_window bring-up

`hello_window::web::start_web(canvas, backend, frames)` exports the real M1 sample
plugin for wasm. `backend` is `auto`, `webgpu` or `webgl2`; `frames = 0` is interactive,
and `1..=10_000` uses deterministic fixed ticks. Unknown backends and excessive
frame counts refuse with `bad_web_backend` and `bad_frame_count`. The clear-surface
plugin is the initial browser raster subset inside regia_render; it does not claim
arena's scene rendering. DOM/GPU state stays in a non-send resource on the browser
thread. `set_web_canvas` adopts the selected canvas before winit attaches input.

The capture fixture emits `regia-web-frame` with backend, presentation/simulation
counts, expected sRGB bytes, skipped frames and suspended-submit count. The native
Rust driver checks every captured pixel within two channel values, then requires
`regia-web-stopped` from winit's browser exit callback before reporting success.
No native exit watchdog/drop worker runs in that browser path. This color check
uses no golden and is not the requested arena/native-golden comparison.

Run matching bindgen over `target/wasm32-unknown-unknown/debug/hello_window.wasm`,
then `REGIA_HELLO_WEB_DIST="$PWD/target/hello-web" REGIA_HEADLESS_CHROME=<binary>
REGIA_WEB_GAMES_REQUIRE_BROWSER=1 cargo test -p regia_app --test browser_hello -- --nocapture`
(on one shell line). The software WebGPU/WebGL2 flags belong to the test driver,
never to a shipped loader or to hardware performance measurements.

Browser native Kira streaming is explicitly unfinished. `from_file_streaming` and
`streaming_from_bytes` return `AudioError::LoadFailed` with
`web_streaming_unsupported`; `from_streaming_factory` is native-only and the browser
`StreamingFactory` has an uninhabited success result. Static/procedural mixing stays
available. Browser device-error polling is not implemented; an empty native error
queue is not evidence of browser audio health or successful user-gesture unlock.

The arena compile recipe is `cargo check --target wasm32-unknown-unknown -p arena
--lib --no-default-features`. Its native recipe retains the existing agent defaults.
The browser recipe omits the native listening-socket agent transport. This is a
compile probe only until an async scene host and compatible render path pass actual
arena browser acceptance; no wasm size/fps is attributed to an unstarted arena.

Development package bring-up (ADR-11302): `regia package --target web --project samples/hello_window --format dir --out /absolute/new-directory`. `--target` aliases `--platform`; it accepts platform names, not Rust triples. Set `REGIA_WASM_BINDGEN` to a wasm-bindgen CLI matching the version in Cargo.lock. The project needs a Rust cdylib exporting async `start_web(canvas, backend, frames)`. The generated index imports that entry with automatic backend selection and interactive frames. Serve the resulting folder over localhost or HTTPS; opening a file URL is not supported.

This first package path accepts only `--profile dev`, no source `assets/` or `content/`, and no native/server/Steam/signing/cache options. It refuses an existing destination and retains it untouched. Builds use `--locked --no-default-features`, preserving a single-thread client without the native agent transport. The common project-policy/license gates and package notices/SBOM still run. No shipping artifact or cook/fetch support is implied. Stable refusal codes: `web_profile_unsupported`, `web_format_unsupported`, `web_option_unsupported`, `web_output_exists`, `web_assets_unsupported`, `web_cdylib_missing`, `web_bindgen_version`, `web_cargo_output_invalid`, `web_entry_missing`, `web_output_invalid`, `web_staging_failed`, `web_publish_failed`.

`regia_platform::web::preload_web_assets(base, files, max_bytes)` is an explicit async HTTP→VFS bridge. It accepts same-origin directory URLs and normalized file names, bounds aggregate decoded bodies to the caller's budget (at most 256 MiB), and returns a `PreloadedMount` only after all files load. Mount it with `Vfs::mount`; subsequent reads/seeks/lists are synchronous memory operations. It does not install persistence or the cooked AssetServer fetch source. `verify_web_fetch()` in hello_window is the browser smoke hook; its driver serves known fixture bytes and verifies read success, HTTP 404, too-small budget, traversal and cross-origin refusal before starting frames. Errors: `web_fetch_limit`, `web_fetch_path`, `web_fetch_unavailable`, `web_fetch_url`, `web_fetch_failed`, `web_fetch_http`; probe errors `web_fetch_fixture_mismatch`, `web_fetch_refusal_mismatch`.

The fixed-frame hello_window probe emits `regia-web-progress` with its frame count and appends nine observed input bits to `regia-web-frame`: W down/up, left mouse down/up, gamepad connect/disconnect, South down/up, left-stick Y up-positive. The browser fixture injects DOM events and standard-layout Gamepad API snapshots, then requires every bit. These are browser/backend integration tests; they do not establish trusted pointer-lock/audio activation or physical-controller acceptance. Automatic fallback is tested with WebGPU absent as well as explicit WebGPU/WebGL2 selection.

`hello_window::web::run_web_smoke` owns the browser smoke logic in Rust: fetch assertions, synthetic keyboard/mouse events and Gamepad objects, callback cleanup and per-pixel checks. The HTML only loads and calls it. Probe callbacks and the mocked Gamepad method remain owned until the stopped event and result POST finish, then are removed/restored. Errors use the `web_probe_` prefix (`property_refused`, `invalid_event`, `counters`, `invalid_color`, `no_document`, `no_canvas`, `no_2d`, `empty_image`, `pixels`, `no_window`, `already_running`, `post_failed`).

The initial package command also inspects the selected wasm normal-dependency tree with Cargo before building. `web_dependency_unsupported` reports the root-to-native-dependency chain for agent/native-network/Steam/OpenXR/Lua, or a native watch/vendor/DXC feature. Optional features not reachable in that selected tree are not rejected. This conservative bring-up policy must be revised when real browser adapters exist; it is not a claim that every rejected feature fails Rust compilation.

Non-atomic wasm `Audio::web_audio_control()` returns the actual cpal mixer context control, or None for offline/suspended output. Its `request_resume()` calls WebAudio synchronously: invoke it directly inside a trusted user event, then await its returned Promise and inspect `state()`. `request_suspend()` also returns the real Promise. `WebAudioState::Locked` means observed suspended, not an inferred permission grant. Reacquire the control after `output_generation()` changes; old handles control only the old context. Atomic/worklet builds do not expose this API.

The smoke probe permits autoplay explicitly in its private Chrome command line, suspends/resumes the real mixer context, starts one engine one-shot, and requires a nonzero output sample clock within 120 animation callbacks. That is digital callback integration only: no trusted gesture or audible-output claim. The normal game loader does not relax browser autoplay policy. Probe errors include `web_probe_audio`, `web_probe_audio_offline`, `web_probe_audio_rate`, `web_probe_audio_not_suspended`, `web_probe_audio_not_running`, `web_probe_audio_callbacks_missing`.

`start_web` adopts the supplied canvas dimensions for its initial logical window size and reports synchronous event-loop registration failures as `web_loop_failed`; it releases the retained canvas on that refusal. Successful registration is not a completion verdict: the fixed-frame stopped-event probe establishes completion separately.

Automatic backend retry can replace a context-bound canvas with a fresh element retaining its attributes/id. Hosts should query the active element again after registration rather than retain a detached pre-retry canvas. The Rust input/pixel probe resolves the current element by id each time.

The sample's current browser host allows one validated startup attempt per page (winit and global tracing have page-level state). Further/concurrent `start_web` calls return `web_loop_already_started` before touching another canvas. Reload the page to retry a failed device/registration attempt. Invalid backend/frame arguments do not consume the attempt.

The Rust smoke probe verifies invalid backend/frame arguments before registration and rejects a repeated registration afterward. A mismatch reports `web_probe_start_refusal_mismatch`; these checks do not relax the 120-frame/pixel/input requirements.

Preload uses Fetch `same-origin` mode and refuses redirects at the request policy level (`web_fetch_failed`), not just after examining a final URL. Serve declared static files directly. The Rust browser probe includes a real HTTP 302 fixture and requires refusal.

Successful smoke results append actual `audio_frames` (advance after the probe's play) and `audio_rate`. On the deferred stopped callback the probe removes/restores its hooks before posting the result, and verifies that the original Gamepad method is restored (`web_probe_cleanup` on failure). The native driver therefore receives completion only after that cleanup, before terminating its private browser.

Two further required input bits follow the first nine: Space/right mouse were observed held in engine resources, then both were cleared by a real DOM canvas blur without sending synthetic up events. The next fixed frame restores focus. This exercises the existing focus-loss release path and prevents a pass from starting with inputs already clear.

The full-client wasm probe also exposed missing UI font-platform tables. Browser text uses the existing embedded Inter/Noto faces without scanning host font files, with the bundled-only Han/Hangul/Arabic/emoji fallback policy. No new font bytes or regional glyph-coverage guarantee is added. `cargo test -p regia_ui --lib web_platform` checks the table independently of browser graphics.

`regia::input` re-exports the existing input crate, so the browser host installs `InputPlugin` and inspects keyboard/mouse state through the umbrella API. The browser fixture uses the installed web-sys PointerEvent constructor (`new_with_event_init_dict`) and explicitly converts a failed canvas cast to JsValue.

Browser crash diagnostics use Date wall time through the platform seam. Native filesystem helpers retain their explicit close ordering; wasm's non-Drop file stubs do not receive explicit drop calls. This is compiler/error-path portability, not browser filesystem persistence.

To check the packaged wasm/glue rather than the bindgen build directory, set `REGIA_HELLO_WEB_DIST` to the successful package folder and `REGIA_HELLO_WEB_MODULE=game`, then run the same required App `browser_hello` test. The identical Rust probe, four backend trials and assertions run against that artifact. This instrumented smoke loads the packaged module through its test loader; interactive generated-index behavior is a separate acceptance check.

The foundation's `verify_browser_frames` performs counter and invalid-argument checks in Rust; its HTML is only init/call/result forwarding. Diagnostic failures are `browser_foundation_mismatch` and `browser_foundation_refusal_mismatch`. Use absolute artifact paths in the environment because Cargo runs integration tests from the package directory.

The std-only host entry `tools/web_browser_smoke.rs` includes those exact App test modules and the existing regia_test_utils temporary-directory module. In a reserved build slot, compile `rustc --edition=2024 --test tools/web_browser_smoke.rs -D warnings -o target/web_browser_smoke`; then run `target/web_browser_smoke hello:: --nocapture` with the same required absolute artifact/browser variables. This only changes how the native test executable is built; every browser assertion remains shared with Cargo's tests. Native engine regression checks remain required.

Compile one suite per standalone executable: default selects hello; add `--cfg regia_browser_foundation` and use output `target/web_foundation_smoke` for the foundation. Supply `--check-cfg 'cfg(regia_browser_foundation)' --check-cfg 'cfg(test)'` in either invocation. This keeps the shared HTTP module instantiated once, satisfying clippy's duplicate-module check without a lint allowance. Run the matching suite filter on its corresponding executable.

## Browser saves and page lifecycle

Spec 141 § 8, ADR-11335. A browser game installs `regia_framework::web_save` storage as
its save store (on wasm: `web_save::browser::start_browser_saves(namespace, build_id,
false)` returns the `WebSaveStorage` to pass to `SaveStore::new`). Saves keep the
unchanged SaveGame bytes in a new OPFS (or IndexedDB) blob, then one IndexedDB
transaction swaps the slot's generation pointer; a damaged current copy loads the previous
generation, and a failed, interrupted or over-quota commit keeps the last committed save.

What an agent sees:

- `save.status` → `store` is `browser_opfs`, `browser_indexeddb` or `browser_memory`
  (no usable storage: the game plays, nothing is saved).
- A save request in `browser_memory` fails with an error containing `web_save_unsaved`;
  it is never reported as saved. In the durable stores a save is accepted, then
  committed in the background: `WebSaveStorage::status()` reports each slot as
  `Committed { generation }`, `Pending` or `Unsaved { code }`.
- Error codes: `web_storage_unavailable`, `web_storage_quota`, `web_storage_interrupted`,
  `web_storage_failed`, `web_save_invalid_id`, `web_save_too_large`,
  `web_save_writer_busy` (another tab of the game holds the writer lease),
  `web_save_conflict`, `web_save_write_unverified`, `web_save_corrupt`,
  `web_save_not_a_save`, `web_save_busy`, `web_save_unsaved`.

Page lifecycle: `visibilitychange`, `freeze`/`resume`, `pagehide`/`pageshow` and `blur`
are queued by listeners and folded by `regia_platform::web_lifecycle` into one suspend
and one resume each, in any order: the same `regia lifecycle: Suspended` /
`regia lifecycle: Resumed` log markers as a native suspend, gameplay time paused while
hidden, the clock origin reset on resume (no hidden time is simulated), and the suspend
autosave as the save checkpoint. The GPU device is kept across hide/show; a context loss
cancels GPU work, recovers when the page is visible and requests a new frame.

Recipe:

1. `cargo test -p regia_framework --lib web_save` (commit/recovery, IndexedDB fallback,
   tabs, unsaved mode, bounded orphan cleanup).
2. `cargo test -p regia_platform --lib web_lifecycle` (50 suspend/resume cycles in five
   browser event orders, back/forward cache, GPU loss and recovery).
3. Real browser: build `cargo build --target wasm32-unknown-unknown -p regia_framework
   --example browser_web_save`, run `wasm-bindgen --target web` on it into a folder, then
   `cargo test -p regia_framework --test browser_web_save` with `REGIA_WEB_SAVE_DIST`
   (that folder, absolute), `REGIA_HEADLESS_CHROME` and `REGIA_WEB_GAMES_REQUIRE_BROWSER=1`:
   `web_save_real_browser_idb_and_opfs` (IndexedDB-only and OPFS stores) and
   `web_page_lifecycle_real_browser` (the page listeners on dispatched events), and
   `web_page_bfcache_real_navigation` (the page navigates away and calls `history.back()`,
   so the browser fires the events itself; a browser that reloads instead of restoring
   reports `nobfcache:<notRestoredReasons>`, refused when `REGIA_WEB_REQUIRE_BFCACHE=1`).
