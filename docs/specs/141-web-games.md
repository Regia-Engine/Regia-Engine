# 141 — Browser games

Status: proposed; ADR-11301. Owner request 2026-11-27; specification lane based on
40b5f71e06 (post-v0.8.0). This is a delivery contract, not an as-built claim.

## 1. Scope and relationship to existing work

Regia **games** run locally in web browsers, including ECS gameplay, animation,
physics, runtime UI, audio, saves and network clients. The editor, cooking tools
and dedicated server remain native. Browser delivery is an additional game target;
native platform gates and release gate A–D remain in force. The phased plan is
[web-games/plan.md](../plans/web-games/plan.md); no phase bypasses an unpassed milestone.
The owner request replaces the older planning position that web games are parked.

Spec 42 and ADR-2536 define a lean product viewer, not a game runtime. Keep
`regia_web::RegiaViewer`, its package formats, size budgets and render limits intact.
Reuse reviewed concepts from its browser loop, fetch cancellation, capability
selection and context-loss handling; do not route games through `regia_viewer`.
The corr-web-viewer report documents pending-frame recovery and transactional
package installation bugs that the game tests must also cover. The viewer-pwa
report (ADR-11224, a separate lane, not assumed merged here) is input for cache
reuse after integration; browser games must not depend on that unmerged API.

Proposed new `regia_web_game` is the Rust browser host and test fixture. Shared
crates gain browser implementations at their `platform/web.rs` seams; explicit
`native_desktop`, `mobile`, and `web` selection must exclude wasm from desktop
fall-through branches. The game host may depend on runtime crates, never on
`regia_editor` or `regia_asset_pipeline`. The native packager invokes the latter.

## 2. Target, package and deployment

### 2.1 Build contract

The Rust target is `wasm32-unknown-unknown`, using the pinned wgpu 30 and the
workspace's matching wasm-bindgen/tool versions. The deliverable command is
`regia package --target web`. Existing packaging uses `--platform`; add `--target
web` as a web selector and `--platform web` as its alias, without renaming native
selectors or interpreting Rust triples as platform names. Contradictory selectors
fail before output is changed. `--server` and browser packaging are incompatible.

A game provides a Rust `cdylib` entry that exports asynchronous startup and teardown
through wasm-bindgen. A shared game plugin registers in the browser host just as
in the native host. No native launcher binary, dynamic Rust library or process
spawning enters the wasm dependency graph. The packager diagnoses unsupported
plugins before compiling, with a reachable dependency/feature chain.

Generate two independent artifacts: `single` (default, no atomics/shared memory)
and `threaded` (§ 4). Both implement the same game API and consume the same cooked
content. The loader probes capabilities **before** instantiation. A failed worker
startup tears down the attempted instance and starts single once; it never imports
a shared-memory module into a non-isolated page or loops between builds.

Use `web-release` (size optimization, LTO, one codegen unit, panic abort); benchmark
speed-sensitive game code before changing profile settings. Run matching
`wasm-bindgen --target web`, then a pinned Binaryen `wasm-opt -Oz` compatible with
the artifact's feature set. Preserve atomics, bulk memory, shared-memory maximum
and worker exports in threaded output. Shipping packaging fails if the pinned
optimizer is missing or validation/browser smoke fails; development may explicitly
skip it and records that fact. Record tool versions, rust flags, compressed and
uncompressed sizes, and content hashes. Test optimized artifacts, not just inputs.
No nightly target rebuild silently becomes a dependency: the threads phase must
prove its pinned toolchain/build-std recipe, or report that phase blocked.

### 2.2 Output and budgets

Output is a static directory staged then atomically published on the build host:
`index.html`, generated module loader/glue, `single/game.wasm`,
`threaded/game.wasm` plus generated worker resources when enabled, a versioned web
manifest and hashed asset packs. Keep symbols/source maps in separate development
output. A client downloads one wasm variant, never both during normal startup.

The new `regia.web_package/1` manifest records build id, game entry, artifact sizes
and BLAKE3 hashes, toolchain/profile, required capabilities, startup asset closure,
pack indexes and per-asset dependencies/variants, budgets and endpoint allowlist.
It references existing cooked assets and pack indexes; it does not alter their
frozen header/layout. Registration, schema/fixture/fuzz coverage and future migration
are implementation work; no format is registered by this specification alone.

Default shipping limits below are **proposed acceptance bars** for the browser
fixture, not measurements of today's engine. MiB means 1,048,576 bytes. Transfer
sizes use Brotli quality 11; report gzip and raw too. Check each wasm variant
individually, and count every eagerly fetched file in startup totals.

| Item | Target | Default hard limit |
|---|---:|---:|
| Selected wasm + glue + loader | 8 MiB transferred | 16 MiB transferred |
| Generated hand-maintained bootstrap template (HTML + inline module) | 4 KiB raw | 8 KiB raw, excluding generated bindgen/worker glue |
| First playable closure, including selected wasm | 24 MiB transferred | 32 MiB transferred |
| Complete acceptance fixture content | 96 MiB transferred | 128 MiB transferred |
| Initial linear memory | 64 MiB | 128 MiB |
| Linear-memory growth maximum, each build | 512 MiB | 512 MiB |

Games can explicitly set larger content/memory budgets in project web configuration;
the size report prints the override and the tested floor changes accordingly. No
silent budget escalation. A fixture missing these bars is a failed phase, not an
excuse to remove gameplay. Native binaries and the viewer keep their own budgets.
Track CPU decoded bytes, GPU residency and peak staging separately from linear
memory. Avoid cloning complete packs or retaining compressed and decoded copies.

### 2.3 Hosting

HTTPS is required outside localhost. Serve wasm as `application/wasm`; compressed
files need correct `Content-Encoding`, `Vary: Accept-Encoding`, and content type.
Immutable hashed files receive long-lived cache headers; the entry/manifest is
revalidated. Reject path traversal, unbounded responses and non-allowlisted origins.
Fetch/CDN CORS and CORP must be compatible with isolation; opaque responses cannot
satisfy integrity checks. Range requests need exposed range headers where CORS
requires them. If a CDN cannot serve ranges, use bounded independently fetchable
chunks, never download the whole world as a substitute.

Threaded deployment supplies `Cross-Origin-Opener-Policy: same-origin` and
`Cross-Origin-Embedder-Policy: require-corp`, on the actual entry response, with
compatible same-origin/CORS/CORP resources. Report `crossOriginIsolated`, worker
and SAB availability. A generated host configuration example and diagnostic page
explain the headers. A plain static host without them remains playable via single.
Embedded cross-origin/iframe deployments default to single unless isolation,
permissions policy and user activation are proven. Do not require COEP credentialless.

A page pack (§ 2.4) sends these headers, and `Cross-Origin-Resource-Policy: same-origin`,
with the single variant too: the page it is embedded in may need isolation (ADR-17446).

Rust owns engine, gameplay, loading and bridge logic. Tiny generated HTML/module
bootstrap, worker and optional service-worker glue are platform resources under
ADR-11301's narrow rule-2 exception, following ADR-2536. No hand-written JS game,
TypeScript application, or separate JS asset/network implementation. Review generated
resource templates and licenses; keep gameplay code out of them.

### 2.4 Page packs

A page pack is a package that ships one cooked scene for a web page (ADR-17446). `[web.page]` in
`Regia.toml` names the scene and its cooked files. The package adds `regia-web-scene.json`
(`web-scene` v1, [`docs/formats/web-scene.md`](../formats/web-scene.md)) and the cooked files as
chunk files under `packs/`. The index feeds § 5's loader. The recipes isolate every file. Budgets
count the index and the startup chunks as first-playable bytes, and every chunk as complete
content, at its size on disk.

In the browser `regia_asset::web::WebPagePack` opens the package over `BrowserWebIo`: `fetch`, the Cache
API and a Web Lock for the generation pointer, all behind `regia_platform::web`. It returns verified
assets, or a whole cooked file joined from its chunks and checked against the file's hash.

## 3. Rendering and quality

Prefer WebGPU when an adapter/device satisfies the game's requirements; otherwise
retry a fresh canvas/context with wgpu WebGL2. Availability is probed, never inferred
from a browser name/version. WGSL remains the source language; wgpu/Naga translates
the WebGL2 path to GLSL ES. Enable the wgpu `webgl` feature explicitly for the
browser game graph; wgpu 30 defaults include WebGPU but not WebGL2, so do not rely
on feature unification through the viewer to supply it. Do not maintain handwritten GLSL or reuse native-only
shader features on fallback. Validate every fallback shader with the real GL backend.

The browser renderer is a capability-selected subset of `regia_render`, not a copy
of the viewer. WebGPU is not assumed to expose all desktop wgpu features, memory
budgets, timestamp queries, subgroup support or float filtering. Request only
supported features/limits and choose passes before allocating resources. Material
cooking emits bounded compatible variants; missing required variants fail packaging.

| Tier | Features and degradation | Default acceptance fixture bar |
|---|---|---|
| Browser Low (WebGL2) | Forward raster, CPU culling and draw lists, vertex-buffer instances, bounded uniform lights, baked lightmaps/SH probes, fixed shadow cascades, fragment tone map, SDR; FXAA or MSAA 1/4 after capability check | 1280×720, 30 fps target; 256 MiB GPU residency policy |
| Browser Standard (WebGPU) | Forward/clustered lighting and compute only where supported, storage-buffer skinning/culling where limits fit, bounded shadows, baked GI + optional screen-space effects, internal HDR only when formats permit | 1280×720, 60 fps target; 384 MiB GPU residency policy |
| Browser High (WebGPU opt-in) | Tested compute VFX, temporal reconstruction and larger light/shadow budgets; each feature remains individually probed | 1920×1080, 60 fps target; 512 MiB GPU residency policy |

Residency is an engine accounting limit, not a queried VRAM guarantee. Dynamic
resolution reduces load inside each tier; it cannot enable missing capabilities.
WebGL2 uses downlevel limits/flags, uniform buffers ≤16 KiB, dynamic alignment from
limits (at least the required 256-byte layout), no compute/storage buffers/storage
textures/indirect draws, no cube arrays or unsupported texture formats. Split draws
and bake variants ahead of time. Skinning uses bounded uniform palettes (split meshes)
or CPU skinning; morphs use CPU/baked variants. GPU particles/procedural generation
use capped CPU simulation or pre-baked meshes. CPU substitutes preserve gameplay,
with visual density reduced. WebGPU High does not imply hardware ray tracing.

Cluster visibility-buffer geometry, GPU sparse volumes, ray queries/path tracing,
advanced GI, virtual/shader-specific paging, OIT and water passes that require
unsupported resources use pre-baked conventional meshes, lightmaps/probes, sorted
transparency and a forward water material. Required game data must not depend on a
visual feature. Unsupported essential material semantics fail the web cook with the
asset id and reason; never silently draw an arbitrary default material. Report exact
disabled passes and shader variants through the agent surface. CPU, GPU and memory
budgets are measured product results; unit tests do not assert wall-clock time.

## 4. Scheduling and threads

Single runs cooperative ECS execution and bounded asynchronous tasks on the browser
loop. No `block_on`, blocking channel waits, `std::thread::spawn`, fs polling or
`std::time::Instant` on unverified wasm paths. Host timestamps come from
`performance.now()`/rAF, and game fixed ticks stay separate from display cadence.
Asset/network tasks yield between bounded work units and honor cancellation.

Local bevy_tasks 0.20.0 `src/lib.rs` selects its multithreaded pool only under
`not(target_arch = "wasm32")`; wasm selects `single_threaded_task_pool` even when
Cargo's `multi_threaded` feature is on. **SAB does not enable Bevy parallel ECS.**
Remove native-only feature unification on the wasm graph and prove cooperative
progress. Keep pinned Bevy versions coupled; no fork or version bump is authorized.

Threaded builds enable wasm atomics/bulk-memory and shared linear memory with an
explicit maximum and a compatible rebuilt standard library when required. A Rust
worker-job seam runs pure decode/transcode and other bounded data jobs on Web Workers,
with explicit ownership, cancellation, completion ordering and shutdown. Start with
at most `min(4, max(1, hardwareConcurrency - 1))` workers; absent/invalid concurrency
uses one. ECS scheduling remains cooperative until an independently reviewed adapter
exists. DOM, WebAudio control and canvas presentation stay on the main thread in
both variants; OffscreenCanvas is not a baseline requirement. Atomics.wait never
blocks the browser main thread. Workers that cannot start or a denied isolated
context select single before gameplay; no duplicate game/plugin initialization.

Shared memory and normal memory artifacts require separate build flags and bindgen
outputs/feature keys; never overwrite one with the other in Cargo's cache. Use one
lane target directory with distinct target/config fingerprints, no extra target trees.
Audio does not require SAB (§ 6), so isolation is an optimization, not a play barrier.

## 5. Assets, streaming and web cook

`regia_asset` receives asynchronous fetch-backed sources and a bounded upload queue.
The startup dependency closure (first scene, collision, minimum mips, UI, sounds)
loads and verifies before `playable`. Stream later cells/LODs/mips by priority and
cancel superseded requests. Keep currently visible resources until replacement
verification and GPU upload succeed. Report bytes, pending dependencies and residency;
progress counts verified bytes and distinguishes cached bytes. Missing optional
high-detail assets use their declared low variant; missing gameplay/collision data
blocks entering that cell. Never simulate incomplete terrain as empty space.

Use HTTP fetch, immutable hashed chunks, AbortController and bounded concurrency
(default four requests). A whole-pack hash is insufficient for progressive reads:
existing independently authenticated entries/chunks must verify before decoding,
otherwise the web envelope adds a hash index without rewriting the old pack format.
Cache API holds verified immutable responses under game id + origin + build hash.
Recheck size/hash on reads; damaged entries are evicted and retried once online.
Offline misses report explicitly. Stage a generation and switch its manifest pointer
only after its startup closure verifies; failed updates retain the last playable
generation. Eviction affects disposable assets, never saves. Cache API alone does
not intercept offline page navigation: optional generated service-worker resources
cache the entry/glue/wasm plus startup closure, install transactionally, and activate
at a safe reload boundary. No mid-session forced worker takeover. Service-worker cache/install logic lives
in a Rust wasm module; generated JS only registers/forwards platform events. Count
its eager module/glue bytes in the startup closure. Reuse reviewed
viewer PWA mechanisms only after they merge and after game-specific tests pass.

Cook assets natively into existing versioned cooked mesh/animation/collision formats
with a web variant selection envelope. No runtime importer, encoder or editor code.
For streamed music/long sounds, web cooking defaults to the existing deterministic
Ogg Vorbis cook (spec 16 § 7, quality 0.4 unless existing per-sound/project quality
settings override it); bounded short effects may explicitly keep WAV/PCM. Vendored
Kira 0.12.5 compiles `sound::streaming` and `from_file` out on wasm32, and
`StaticSoundData::from_cursor` decodes the whole asset into one `Vec`; short effects
may use `from_cursor`, while long sounds need a Regia `SoundData` that pulls Symphonia
in bounded chunks rather than holding full PCM in linear memory. Cap decoded-ahead
buffers and test loop/seek boundaries, and verify the streaming module is absent on
wasm and a long cue does not hold its full PCM. Keep asset ids, loudness
metadata and native cook settings unchanged; web selection lives in the new target
envelope, with no new field added to a frozen sound format. Do not ship FLAC/WAV
music merely because it was the source default. Other formats require explicit web
decoder capability and budget proof. Mesh/animation/collision bytes remain their
existing cooked representations, with browser-compatible buffer layouts/LOD and
bounded pack compression; the browser never imports raw glTF or runs mesh encoders.
KTX2 is the texture container, **not itself a universal GPU compression format**.
Use Basis Universal ETC1S for ordinary color and UASTC for quality-sensitive normal/
mask content, as compatible KTX2 payloads. The pipeline phase must select and document
a permissive Rust implementation/binding and its license before adding it. No blanket
exception for C/C++ texture libraries (ADR-1593 covers media, not texture codecs).
If no compliant transcoder is available, ship pre-cooked BC/ETC2/ASTC variants plus
bounded RGBA8 fallback and record the Basis implementation gap; Basis is not marked
complete until a licensed implementation and tests exist.

Transcode only to advertised formats: BC where available, ETC2/ASTC where advertised,
otherwise RGBA8 (RG8 only when supported and the material expects it). WebGL2 checks
wgpu features/extensions too; neither mobile nor desktop user-agent strings select
a format. Preserve sRGB/linear semantics, normal conventions and mip chains. Charge
RGBA expansion and staging against tier memory; drop top mips or reject before
allocation. Web cook strips unsupported graph nodes or bakes an explicitly equivalent
variant; it never changes the original source material or frozen native format.

## 6. Audio and input

`regia_audio` gets an explicit browser WebAudio backend, preserving buses, cues,
spatial emitters, streaming and mixer commands. Prefer the workspace's vendored Kira 0.12.5 → cpal WebAudio path (its wasm
dependency enables cpal `wasm-bindgen`); prove the
actual crate graph and callback behavior rather than assuming native audio works.
Local cpal 0.18.2 has WebAudio support; implementation must test the workspace's
resolved version. Do not substitute unconnected DOM audio tags for engine mixing.
The single build must play without SAB; any worklet/ring-buffer optimization requires
its own proven non-shared path or stays an optional threaded optimization.

Start with `AudioContext` suspended and expose `audio_locked`. A trusted user
pointer/key gesture calls resume in that event's activation scope; no synthetic
agent click claims to unlock audio. Note the atomics split: cpal 0.18.2's WebAudio
host runs `AudioContext.resume()` synchronously inside `play()` on the single build,
while its `target_feature = "atomics"` branch defers `resume()` to a `spawn_local`
task outside user activation; the threaded build must call `resume()` itself inside
the trusted event or avoid cpal's atomics command loop, and carry a threaded unlock
check beside `web_audio_single_needs_no_sab`. Show an accessible Start/Enable sound control.
Await resume results, show denial/retry state, and bound/discard stale queued one-shots
instead of playing a startup burst. Hidden/frozen pages suspend audio; visible pages
resume only if permitted, otherwise request another gesture. Decode supported cooked
audio in Rust for consistent formats. Native low-latency/device selection, capture
and custom unsupported DSP are capability refusals; microphone capture is optional,
permission-gated and never requested automatically. Browser sample rate is queried;
resample and retain game-time scheduling across interruption.

`regia_input::platform::web` maps DOM keyboard physical codes and text/IME separately,
mouse buttons/wheel, pointer events and touch contacts into existing action maps.
Canvas focus, DPR/resize, CSS coordinates and safe-area insets are explicit. Clear
held keys/buttons, relative deltas and active touches on blur, lock loss or suspend.
Only captured game gestures suppress page scrolling; controls remain keyboard usable.

Pointer lock and fullscreen require trusted user activation and promise/error paths;
escape returns to a visible pause UI, never immediately reacquires lock. Relative
motion is used only while locked. Browser shortcuts and reserved keys remain outside
game control. Poll Gamepad API each visible tick, with connect/disconnect, standard
mapping/dead zones and a documented remap UI for unknown layouts; rumble is optional.
Touch uses pointer capture/cancel, virtual sticks/buttons, multi-touch ids and a text
input overlay for virtual keyboards. Use the same runtime UI/action maps as native.

## 7. Networking and security

Browsers have no raw UDP/listening socket. Add nonblocking async-fed bounded adapters
to `regia_net`: WebTransport over HTTP/3 datagrams first when available and a binary
WebSocket (`wss`) message fallback. Existing native QUIC (`net-quic`, quinn) is not
WebTransport: the server needs an HTTP/3 WebTransport endpoint, origin validation and
browser-trusted TLS certificate. API presence alone is insufficient; a blocked UDP/
HTTP3 path times out under a connection watchdog and tries WSS once. Never disable
certificate verification or enable insecure origins in shipping builds.

Keep the existing datagram endpoint interface through queues, with logical peer ids
rather than exposing fictitious UDP addresses as identity. If compatibility needs a
SocketAddr token, allocate it internally and bind it to authenticated identity;
`CryptoMode::Auto` must never treat a browser/relay token as trusted loopback. Each
WT datagram/WS binary message carries one bounded sealed Regia record; respect
WT `maxDatagramSize`, account for crypto/framing overhead and the native protocol's
payload cap. Reject oversize before send; protocol fragmentation/reassembly stays
bounded and versioned. WT streams carry bounded session/control data, not a hidden
replacement for the datagram lane.

WSS is reliable and ordered, with head-of-line delay: report `reliable_only` and
transport stats to session policy. Cap `bufferedAmount` and inbound queues; coalesce
unsent snapshots before sealing, preserve ordered reliable control, and never assign
a record counter to bytes that were not admitted to the queue. Games requiring
unreliable latency can refuse fallback explicitly; otherwise lower snapshot rate
and expose degraded latency. Reconnect/fallback establishes a fresh authenticated
session and resynchronizes; never reuse packet counters/keys or silently carry a
live Noise session onto a new connection. Nested retransmission/congestion policies
must recognize the stream transport instead of growing unbounded stale queues.

Native servers/listen hosts reach browsers through a native browser gateway on the
relay/hub. It terminates HTTP3/WSS and forwards bounded opaque sealed records to a
native transport endpoint; authentication binds route, game/content hash and server
identity. The hub handles session discovery and expiring join grants, with allowed
origins, quotas, admission/rate limits, and no private addresses or long-lived secrets
in static packages. A browser can host local solo gameplay but is not a reachable
listen/dedicated server; multiplayer hosting uses the native hub/relay. No UPnP, LAN
broadcast, raw Steam sockets, or client UDP hole punching in the browser.

Preserve the existing sealed protocol (Noise NX via snow, record authentication,
replay window, rekey, pinned server identity, cookies/admission, resumption policy).
Compile its pure-Rust crypto on wasm, using browser `crypto.getRandomValues`: the
wasm graph requires `getrandom` `wasm_js` feature unification plus
`--cfg getrandom_backend="wasm_js"` appended to the existing `[target.wasm32-unknown-unknown]`
rustflags (never replacing `.cargo/config.toml` path remaps). Do not replace Noise with a Web
Crypto primitive that lacks the same algorithms or claim TLS protects against a
relay. Browser trusted TLS authenticates the gateway; a separately pinned/server-
authenticated join descriptor authenticates the end server. Fail closed on missing
entropy, bad identity or downgrade. Do not expose keys/tokens through the agent
bridge, logs, cache API or saved diagnostic files. Test byte-level interoperability
with native and reject replay/tamper across both transports without changing wire
semantics; a necessary wire change requires its own version/migration ADR first.

## 8. Storage and lifecycle

Saves/settings use async `regia_framework` storage through a browser seam: OPFS for
save blobs where supported, IndexedDB transaction-backed blobs as fallback; no
`std::fs`/arbitrary directory paths. Both are origin-scoped, quota-limited and may
be evicted. Request persistent storage as a user-visible option, never promise it.
Use stable game/save ids across build hashes, versioned existing SaveGame bytes,
checksums, bounded sizes, and cross-tab writer arbitration. OPFS writes a new blob,
closes/flushes it, then commits a small IndexedDB generation pointer; readers accept
only committed checksummed generations. Do not assume atomic rename or synchronous
OPFS handles on the main thread. Interrupted/orphan writes are recovered/collected
without destroying the last save. Export/import via explicit user download/file
selection is the backup path. Quota denial/private-mode/API absence show save state
and permit in-memory play; do not report an unsaved game as saved. Persist no keys.

Use the Android suspend model: `visibilitychange(hidden)`, page freeze and pagehide
stop frame/tick submission, release captured input and suspend audio; make an
incremental async save checkpoint while runnable. Unload/beforeunload is not a
guaranteed save opportunity. A hidden multiplayer client does not keep simulation
alive with a busy timer: notify if possible, then native authority times out/parks
it; resume uses a fresh snapshot or reconnect. Solo games pause without consuming
an accumulated wall-time backlog. Visible/pageshow resumes resources and fixed
clocks after resetting elapsed-time origin, never replays thousands of ticks.

Browser visibility does not inherently destroy the GPU device. Reuse retained
resources when valid; separately handle WebGPU device loss/WebGL context loss,
cancel outstanding work, reacquire/recreate and upload from verified CPU/cache
assets. Recovery is transactional and requests a new frame after a pending-frame
loss. BFCache pageshow and repeated hidden/visible transitions are idempotent.
Browser shutdown cannot guarantee final log flushing or native crash bundles.

## 9. Determinism and lockstep

Wasm IEEE float operations are not a blanket guarantee of native/wasm bit identity.
NaN payloads, relaxed SIMD, native FMA contraction, transcendental libraries and
subnormal handling differ. Existing `regia_detsim` FTZ/DAZ guards do not set wasm CPU
flags. Lockstep requires one documented arithmetic profile: fixed tick/seed/order,
canonical NaNs at serialization/hash boundaries, software-consistent subnormal
handling where required, existing deterministic math functions rather than browser
Math, no relaxed SIMD or fast-math, no data races/unordered reductions, and explicit
fused/non-fused math policy. Rendering/audio floats never enter authoritative hashes.

Default browser multiplayer is server-authoritative prediction/interpolation. A
lockstep session advertises a determinism profile hash (code/content/math policy)
and is refused if profiles disagree or native↔wasm proof is missing. Do not silently
switch an already-started lockstep game to another simulation model. Run at least
10,000 fixed ticks from a checked-in seed/input corpus in Chrome, Firefox, Safari
and native x86_64/aarch64, with per-tick state hashes; single/threaded must match.
Include denormals, signed zero, NaNs/infinities at validation boundaries, arithmetic
edge cases and replay/resync. Mismatches give first tick/component diagnostics.
No claim that physics or an arbitrary third-party library becomes deterministic
merely because it compiled to wasm. Until proof passes, lockstep is unavailable
and authoritative sessions remain playable.

## 10. Browser agent protocol

A development-only Rust wasm facade exposes the existing request/response envelope,
method discovery, `expect`, `wait_until`, input actions and screenshot/step primitives.
A native devtools adapter drives Chromium CDP or Firefox/Safari WebDriver evaluation
and forwards to `window.regiaAgent` on the selected page/frame. No browser TCP listener
or MCP server is assumed. Native `regia_agent` remains the protocol endpoint; it
routes commands to the browser via a local authenticated bridge. Preserve request
ids, async completion/cancellation and existing permissions. A per-run random token,
explicit page/origin/frame allowlist and localhost-only native listener prevent
arbitrary websites from attaching. Do not ship the token in a URL or static manifest.
The production package omits the facade, token and control listener entirely.

Proposed additive methods (implementation registers schemas and version negotiation):
`web.capabilities`, `web.package_status`, `web.storage_status`, `web.lifecycle_status`,
`web.network_status`. They expose selected backend/tier/disabled features, isolation/
worker choice, verified progress/cache, committed save state, audio/input locks,
suspend reason and transport/queue stats, without secrets. Existing screenshot,
wait/expect and fixed-step methods are reused; names must match discovery on the
implementation base. Screenshots use an explicit capture render target/readback,
not a discarded canvas buffer; handle tainted/security failures. Protocol simulation
steps cannot spoof user activation or permission prompts. Trusted input proof is a
separate devtools/WebDriver action and is recorded as such.

New errors are lowercase ASCII/digits/underscore, at least `web_unsupported`,
`web_headers_missing`, `web_worker_failed`, `web_asset_integrity`,
`web_audio_locked`, `web_storage_quota`, `web_transport_unavailable`,
`web_lockstep_unverified`, `web_bridge_denied`. The implementation adds
`book/agents/web-games.md`, method schemas, CLI coverage and `book/COVERAGE.md` rows
alongside each feature. Do not register these methods as built in this spec lane.

## 11. Features unavailable in browsers

This is a platform capability boundary, not permission to remove shared APIs.
Packaging reports each required unsupported feature with its fallback or refusal.

| Existing feature | Browser fallback / consequence |
|---|---|
| Desktop editor, cooking/importers, native plugins/tool processes | Native authoring and ahead-of-time web cook; editor is not packaged |
| Rust dylib hot reload, native extension ABI | Full wasm rebuild and page reload, optional exported dev snapshot; no native plugin loading |
| Raw UDP/Steam sockets, port mapping, LAN discovery, dedicated/listen hosting | § 7 WT/WSS gateway and native hub/server; no browser-hosted inbound server |
| Steam SDK overlay, account/cloud/achievements integration | Explicit web identity/service integration if supplied; local saves/export; unsupported Steam calls refuse |
| Native OS filesystem/watchers, arbitrary imports and synchronous IO | Fetch/cache for assets, OPFS/IDB for saves, explicit file picker/download; no filesystem polling |
| Native task pools, affinity/priority and blocking simulation threads | Cooperative ECS; optional isolated worker jobs, § 4 |
| Vendor GPU SDKs (DLSS/XeSS), RT/path tracer, mesh/advanced compute features | § 3 raster/baked tiers and spatial/compatible temporal AA; capability refusal for essential features |
| Native OpenXR loader/headset runtime | Flat-screen game/simulator input; required XR-only games refuse packaging. WebXR needs a separate port/spec and is not implied by this target |
| HDR10/scRGB output, exclusive display modes, explicit VRR/present control | SDR canvas and browser rAF pacing; no guarantee of display HDR, exclusive mode or native present timing |
| Native HID/SpaceMouse, unbounded cursor control, global hotkeys | DOM input/Gamepad/touch and gesture-gated pointer lock; unavailable device actions reported |
| OS clipboard, vibration, fullscreen and window management | Permission/gesture-gated browser APIs where present; UI/manual copy fallback; one canvas |
| Native audio device selection/low-latency capture and codecs needing unavailable platform APIs | WebAudio mixer, optional consented media capture; ahead-of-time supported audio; unsupported codecs rejected |
| Native video capture/encoders, hardware decode assumptions | Optional probed browser media support or offline pre-encoded content; recording unavailable until separately implemented |
| OS crash dump/signal handler, process exit/watchdog, system memory/VRAM counters | Bounded browser error report and engine accounting; page-owned teardown; no crash-dump guarantee |
| Native agent socket/MCP listener and local directory access | Development devtools bridge, § 10; production bridge omitted |
| Native lockstep floating-point assumptions | § 9 proof-gated profile or server-authoritative play; no unverified lockstep |
| Unbounded world residency, sparse volumes or large shader/texture limits | Progressive cell/LOD/mip budgets and web variants; incompatible games fail web packaging |

The foundation phase audits actual transitive crates too (native C/assembly build
scripts, mmap, environment/process APIs, randomness, timers, Lua/other scripting
backends and reflection). Rust source alone does not guarantee a browser build.
A scripting runtime must compile without native dynamic libraries/OS access and pass
its sandbox tests; otherwise a game requiring it is refused pending a separate port.
Do not promise all existing game plugins will run without port work.

## 12. Verification contract

Each phase writes failing acceptance tests before production changes; test names
and ownership are in the plan/briefs. Core logic tests use deterministic counters,
fixed steps and injected APIs, no sleeps or elapsed-time assertions. Browser tests
exercise generated, optimized packages and actual network/storage APIs. Never bless
goldens in a lane; renderer proof can use analytic pixels/draw counters and captures
for lead review. Missing browser/driver/server is a failing required lane check,
not a silent skip. `wasm-bindgen-test` runner versions match wasm-bindgen exactly.

| Host / mode | Required evidence |
|---|---|
| the test machine, headless Chrome + Firefox | wasm-bindgen-test for runtime seams, actual package startup/input/save/network tests; WebGPU when available and forced WebGL2; isolated threads and no-header single fallback |
| the test machine, browser without WebGPU | Forced WebGL2 gameplay, shader validation, capability-disabled features, no-GPU readable refusal |
| Mac, Safari + Chrome | Real browser game launch, WebGPU if advertised, forced WebGL2, audio trusted unlock, OPFS/IDB, lifecycle, isolated/non-isolated selection; native aarch64 hash comparison |
| Windows 3080, Chrome + Edge | Short real-driver package play, input/audio/save/network proof; Windows native regression checks when affected |
| Native Linux/Windows/Android/macOS | Scoped checks/tests for changed shared crates; Android suspend regression; Mac build on Mac, never Linux cross-compile |

Probe/test modes are dimensions, not a promise every browser supports every API.
Unavailable WebGPU/WT/SAB must prove the designated fallback. Available WebGPU must
also be exercised; software browser rendering is labeled and is not GPU/perf proof.
Headless tests do not establish audible output or trusted autoplay unlock: retain a
short headed/trusted-input run and output capture on the Mac/Windows host. Safari
uses WebDriver/native harness when wasm-bindgen-test cannot drive it; it is not
replaced by Chromium-on-Mac or WebKit on Linux.

Record browser/OS/tool versions, requested/actual backend, headers/isolation, worker
count, transport, memory/transfer sizes, fixture/content hash and evidence paths.
Performance runs use a fixed input/camera trace after warm-up: 600 frames with
p50/p95 CPU frame intervals and GPU timings only when available; tiers target the
rates in § 3, p95 ≤ 33.3 ms Low / 16.7 ms Standard and High on named reference hosts.
Report stalls and residency separately; these are recorded acceptance measurements,
not crate-test clock asserts. The lead names the reference GPU/browser before the
performance phase; no invented low-end device coverage. Run a 30-minute playable
soak with input, streaming, saves, audio and native-server reconnect, plus 50
hide/show cycles and offline/cache-corruption/update cases. Keep farm device runs
short; browser desktop soak uses the reserved host.

Release completion requires all plan acceptance rows with evidence, browser support
and exclusions documented, current native gates green, scoped preflight and owner
review of any unmet bars. This specification does not declare browser support shipped.

## 13. Sources inspected and public references

This change used repository documents and installed permissive crate sources only;
no internet browsing and no proprietary source. URLs identify primary specifications
for builders to consult when their lane permits it; they were not fetched here.

- Repo: specs 12, 16, 21, 23, 42, 120 and 140; ADR-2536/2541; `regia_web`,
  `regia_net::{socket,crypto}`; `regia_xr` manifest (native dynamic loader);
  spec 26 output row; workspace manifest and existing web-release profile.
- Local registry: bevy_tasks 0.20.0 `src/lib.rs` wasm pool selection; wgpu 30.0.1
  Cargo feature definitions (WebGL is opt-in); Kira 0.12.6 wasm cpal features; cpal
  0.18.2 WebAudio host. Also inspected workspace `vendor/kira/Cargo.toml`: the
  actual pinned fork is 0.12.5 (MIT OR Apache-2.0), with cpal wasm-bindgen enabled.
  These are design evidence, not proof the full game dependency graph builds.
- WebGPU / WGSL: <https://www.w3.org/TR/webgpu/>, <https://www.w3.org/TR/WGSL/>.
- WebAssembly core (numeric semantics and threads proposal):
  <https://webassembly.github.io/spec/core/>, <https://github.com/WebAssembly/threads>.
- HTML cross-origin isolation / lifecycle: <https://html.spec.whatwg.org/>.
- Fetch / Service Workers: <https://fetch.spec.whatwg.org/>,
  <https://www.w3.org/TR/service-workers/>.
- KTX2 / Basis Universal: <https://registry.khronos.org/KTX/specs/2.0/ktxspec.v2.html>,
  <https://github.com/BinomialLLC/basis_universal> (format/design reference, not
  authorization to add its C++ implementation).
- Web Audio, Pointer Lock, Gamepad, Pointer Events:
  <https://www.w3.org/TR/webaudio/>, <https://www.w3.org/TR/pointerlock/>,
  <https://www.w3.org/TR/gamepad/>, <https://www.w3.org/TR/pointerevents/>.
- WebTransport / WebSockets: <https://www.w3.org/TR/webtransport/>,
  <https://websockets.spec.whatwg.org/>; Noise: <https://noiseprotocol.org/noise.html>.
- OPFS / IndexedDB / Storage: <https://fs.spec.whatwg.org/>,
  <https://www.w3.org/TR/IndexedDB/>, <https://storage.spec.whatwg.org/>.
