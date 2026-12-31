# 03 — Workspace and dependencies

All versions are pinned in the root `Cargo.toml` `[workspace.dependencies]`; member crates use
`{ workspace = true }`. The skeleton was verified with `cargo check --workspace` on 2026-10-03
(rustc 1.99.0, Linux x86_64 host only — the Windows and Android graphs are first built in M0/M1).

## 1. Dependency table

| Crate | Version | Used by | Why / notes |
|---|---|---|---|
| bevy_ecs | =0.20.0 | ecs | Archetype ECS, parallel scheduler, change detection, relationships (hierarchy). Facade: `regia_ecs`. Feature `trace` (v0.1.4, ADR on frame telemetry): one span per system run, timed per system by `FrameProfiler` for telemetry's `top_systems`. Stable 0.20.0 since ADR-258. |
| bevy_reflect | =0.20.0 | ecs | Reflection, type registry, reflect-driven serde. Features `glam`, `uuid`, `smallvec`, `reflect_documentation` (doc comments for `describe_type`, `specs/23` § 1; enabled in M2). |
| bevy_tasks | =0.20.0 | core, phys_core (optional `parallel` feature), detsim | Thread pools used by bevy_ecs; reused for engine jobs, `Mode::Fast` scoped physics solving (off by default in `regia_phys_core`, ADR-14317) and `regia_detsim::par`, the ordered parallel map and fold over fixed chunks (ADR-16119). |
| bevy_state | =0.20.0 | ecs, app | Game states: `States`/`SubStates`/`ComputedStates`, `OnEnter`/`OnExit`/`OnTransition`, `in_state`, `DespawnOnExit` (MIT/Apache, adopted 2026-10-08, port catalogue G1). `default-features = false`, features `std`, `bevy_reflect` (no `bevy_app`: `regia_app` runs the `StateTransition` schedule itself). Facade: `regia_ecs::state`. **Version-locked with `bevy_ecs`; bump together.** Pulls `bevy_state_macros` and `variadics_please`. |
| glam | 0.33.12 | all | Math. **Must** match bevy_reflect's, glamx's (rapier) and kira's glam. |
| bytemuck | 1.25 | core, render, asset pipeline (`texture_gpu` uniforms, ADR-16020) | GPU buffer packing (`#[repr(C)]` + `Pod`). No encase — layouts are hand-written with static size asserts. |
| uuid, blake3 | 1.27, 1.8 | core (uuid), asset, cli, render | Asset ids; content hashing for cache keys and pak-freshness checks; the persistent pipeline cache checksum and shader hash (render). |
| smallvec, parking_lot, crossbeam-channel | | core (smallvec, parking_lot), world | Utilities. |
| thiserror / anyhow | 2 / 1 | libs / bins | Typed errors in libraries, `anyhow` only in binaries and tools. |
| tracing (+ subscriber, tracy) | 0.1 | all | Logging + profiling spans. `tracy` cargo feature enables `tracing-tracy`. |
| profiling | 1.0.18 | lookdev (optional) | Already in the graph through wgpu-core. lookdev's opt-in `wgpu-spans` feature enables `profile-with-tracing` so `partner_chase --census` sees wgpu-core's own create calls (hitch hunt, `specs/27` § 2.4). Never a runtime dependency. |
| android_logger, log | | core (android) | Route logs to logcat. |
| serde, ron, postcard, toml | | core, ecs, asset, render, cli, agent, xtask, 2d | RON for human-edited data (scenes, configs, `.meta`; `regia_core` peeks the format `version` field); postcard for cooked binary; TOML for `Regia.toml` and `.regia/agent.toml` (M11). `regia_render` parses its GPU tier table (`quality/gpu_tiers.ron`, ADR-157) with serde + ron. `cargo xtask smoke` writes one tiny uncompressed pak so the lobby row can stream it. |
| lz4_flex, memmap2 | | asset, telemetry (lz4_flex only) | Pak compression (fast decode, pure Rust) and mmapped reads on desktop. |
| winit | 0.30.13 | platform | Windowing + event loop. Feature `android-game-activity`. Vendored at `vendor/winit` (Apache-2.0, ADR-15354) and selected with `[patch.crates-io]`. Coupled to egui-winit. |
| smithay-client-toolkit, wayland-client | 0.19.2 (`default-features = false`), 0.31.15 (features `system`, `dlopen`) | platform (Linux, feature `window`) | The Wayland data device for OS file drops, which winit 0.30 does not deliver (`regia_platform::os_drop`, ADR-14937). The listener binds `wl_data_device` on winit's own `wl_display` (wayland-client's `system` backend wraps a foreign display) with its own event queue. Both are the versions winit 0.30.13 already locks, so no new crate or version enters the graph; MIT. Coupled to winit: bump with the GPU/UI group (§ 2). |
| libc | 0.2 | platform (linux, freebsd, macos, ios, android), render (linux, freebsd, macos, android, windows), core (native), script_lua (unix), asset (unix), detsim (linux, freebsd, android, macos), net (unix, windows) | `_exit` when a game ends on Android (ADR-013); `sysctl`/`procctl`/`kenv` and shared POSIX calls on FreeBSD (`platform/freebsd.rs`, ADR-15360). `setpriority` drops the renderer's sky worker to nice 19 so background bakes never take the frame thread's core (`specs/27` § 2.4). `atexit` for the pipeline-warm exit hook on Windows too (`regia_render::platform`). `process_vm_readv`/`mincore` for the code-residency keeper (`regia_core::residency`, ADR-125). The `O_NOFOLLOW`/`O_NONBLOCK`/`ELOOP` constants for opening Lua mod files (`regia_script_lua::files`, ADR-2385). `O_NOFOLLOW`/`O_NONBLOCK` opens for `mods://` (`regia_asset::mods_vfs`, ADR-2418). Already in the lockfile through std-adjacent crates. `regia_detsim` reads `CLOCK_THREAD_CPUTIME_ID` for the tick profiler (Linux, FreeBSD and Android; macOS thread clock value 16; ADR-8498). `regia_net` sets `SO_REUSEADDR` before `bind` on `LanSocket` (ADR-7989). MIT OR Apache-2.0, the same licence as the existing row. |
| android-activity, ndk, jni | 0.6.1, 0.9, 0.22 | platform (android) | GameActivity glue, AAssetManager, Java calls (soft keyboard, vibration, etc.). |
| `com.google.android.play:asset-delivery` (Gradle, Java) | 2.2.2 (Play Core SDK Terms of Service, not an open source licence) | generated Android project only | Store asset packs: added by `regia package --platform android` only for a project with `fast_follow` or `on_demand` chunks, never compiled into a Rust crate (spec 40 § 2.6, ADR-1876). The pin is `ASSET_DELIVERY_VERSION` in `regia_cli::android`. |
| `com.google.android.gms:play-services-code-scanner` (Gradle, Java) | 16.1.0 (Android SDK / Google Play Services Terms of Service, not an open source licence) | generated Android project only | Google Code Scanner for companion handoff QR scanning without declaring `CAMERA` permission; never compiled into a Rust crate (spec 146 § 9, ADR-16558). The pin is `CODE_SCANNER_VERSION` in `regia_cli::android`. |
| gilrs | 0.11 (0.11.2) | input (desktop) | Gamepads on Linux, macOS and Windows. **Not available on Android, not used on FreeBSD** (its FreeBSD backend lists no devices and needs `libudev`; `regia_input` reads evdev there, ADR-15360). Vendored at `vendor/gilrs` through a direct workspace dependency and `[patch.crates-io]` (ADR-11245, MIT OR Apache-2.0; bundled SDL mappings: zlib). Announces an unannounced WGI backend pad before its first input; see `vendor/gilrs/REGIA-PATCHES.md`. Reapply or retire the patch on an upgrade. |
| *(no crate)* | — | input (desktop) | SpaceMouse HID (spec 29, ADR-219): no HID library. Linux reads `hidraw` with std (sysfs + `/dev/hidrawN`); Windows uses `windows-sys` (above). macOS (ADR-16880) uses IOKit's HID manager through `objc2-io-kit` 0.3 and `objc2-core-foundation` 0.3 (both `Zlib OR Apache-2.0 OR MIT`, bindings only, no C compiled, macOS target dependencies of `regia_platform`). `hidapi` (MIT, bundles C hidapi under BSD) was rejected as larger than needed and C-compiling. |
| windows-sys | 0.61 | platform (Windows), detsim (Windows), core (Windows: `GetFileType`, ADR-16830) | Win32 calls for `regia_platform` services: locale (`GetUserDefaultLocaleName`), memory (`GlobalMemoryStatusEx`), `ShellExecuteW` for `open_url`, registry version keys, `FlashWindowEx`, `SHGetKnownFolderPath` + `CoTaskMemFree` (Saved Games folder, `Win32_System_Com`), `SetThreadPriority` (background mode for the pak integrity thread, ADR-172), raw HID for the SpaceMouse (`regia_platform::hid`: SetupAPI enumeration, `hid.dll` attributes/caps, `CreateFileW`/`ReadFile`; features `Win32_Devices_DeviceAndDriverInstallation`, `Win32_Devices_HumanInterfaceDevice`, `Win32_Storage_FileSystem`, `Win32_System_IO`, ADR-219), `SetConsoleCtrlHandler` (`regia_platform::console_ctrl`, feature `Win32_System_Console`, ADR-1886). Already in the lockfile through winit/wgpu. M1 (ADR-013). `regia_net` also uses it directly on Windows (DACL checks for private net files: `private_file` for identity keys and known hosts (`server.key`, `known_hosts.ron`), `windows_acl` for admin tokens, native-crash terminate; features `Win32_Security`, `Win32_Security_Authorization`, `Win32_System_SystemServices`, `Win32_Storage_FileSystem`, `Win32_System_Threading`, ADR-4828). The crash uploader obtains Windows file identity through `regia_platform::open_file_identity` (`GetFileInformationByHandle`, `Win32_Storage_FileSystem`, ADR-4821/ADR-4852); it adds no direct Win32 dependency. Editor hot reload also uses loaded-module enumeration (`Win32_System_ProcessStatus`, `Win32_System_Threading`; MIT OR Apache-2.0). Job objects for play-in-editor child processes (`regia_platform::child_bind`, feature `Win32_System_JobObjects`, ADR-2682). Job children start suspended and are resumed once assigned (`ChildGroup::spawn`: `CreateToolhelp32Snapshot`/`Thread32First`/`Thread32Next`, feature `Win32_System_Diagnostics_ToolHelp`, ADR-7548). `regia_agent` uses it on Windows only for the agent local transport's named pipe (`Win32_System_Pipes`: `CreateNamedPipeW`/`ConnectNamedPipeW`/`DisconnectNamedPipe`/`SetNamedPipeHandleState`; the owner-only DACL is `regia_net::private_file`, spec 23 § 2, ADR-5708). `regia_detsim` calls `GetThreadTimes` for the tick profiler (`Win32_System_Threading` and `Win32_Foundation`, already enabled, ADR-8498). `regia_audio` uses it on Windows for the `SetThreadPriority` fallback of its audio stream threads and, in the `stream_reopen_handles` test, `GetProcessHandleCount` (`Win32_System_Threading`, already enabled, ADR-12393). `regia_platform` reads the active keyboard layout with `GetKeyboardLayout`, `MapVirtualKeyExW`, `ToUnicodeEx` and `GetKeyboardLayoutNameW` (`Win32_UI_Input_KeyboardAndMouse`, ADR-14602); the Linux keymap reader opens libxkbcommon and libX11 with `libc::dlopen` and adds no crate. |
| dirs, arboard | 7, 3.6 | platform | User data paths; clipboard (desktop, text only: `default-features = false`, because the default `image-data` feature pulls `image` into runtime crates). |
| wgpu | 30 | render, editor, xtask, agent (the render-out AOV pass, ADR-1521; tests, ADR-515), asset pipeline (channel packs and texture effects, ADR-16020), viewer (feature `webgl` on wasm32 only, ADR-2539), looks (optional, features `gpu` and `viewer`, ADR-2538) | GPU abstraction: Vulkan, DX12, Metal. Coupled to egui-wgpu. Opt-in `static-dxc` feature (`regia_render`/`regia`, Windows x86_64): pulls `mach-dxcompiler-rs` (statically linked DXC, MIT/Apache-2.0 via wgpu-hal) for the DX12 fallback backend. `cargo xtask smoke` opens one headless device for the alpha GPU session. |
| wasm-bindgen, wasm-bindgen-futures, js-sys, web-sys | =0.2.129, 0.4.79, 0.3.106, 0.3.106 (already in the lockfile through wgpu and winit) | web player (`regia_web`, on wasm32 only, ADR-2541) | The browser boundary of the web player: the JS class, promises, DOM events, `fetch`, `requestAnimationFrame`. MIT OR Apache-2.0. `wasm-bindgen` is pinned exactly because the `wasm-bindgen-cli` tool must match it (`cargo xtask web-player` checks). |
| naga_oil | 0.23 | render | WGSL module composition (`#import`, `#ifdef`) on top of naga 30. |
| naga | 30 | render, looks (dev: `wgsl-in` + `glsl-out`, the GLSL ES 3.00 translation tests of the look shaders, ADR-2538) | Direct dependency so composed modules can be passed to `wgpu` (`naga-ir`), so `check-shaders` can emit SPIR-V (`spv-out`), and so the same gate can parse WGSL outside `regia_render` (`wgsl-in`). `hlsl-out` (ADR-295, no new crate, same MIT/Apache-2.0 licence) lets a Linux test translate every engine shader to HLSL Shader Model 6.0, the DX12 path's first half; wgpu already enables it on Windows. `msl-out` (ADR-2644, no new crate, same licence) lets the shader permutation matrix (`check-shaders --matrix`) translate every composed module to Metal Shading Language with wgpu's Metal options on any host; wgpu already enables it on macOS. **Vendored and patched** at `vendor/naga` (ADR-10117, MIT OR Apache-2.0, the crates.io 30.0.1 archive), wired through `[patch.crates-io]` so wgpu-core and wgpu-hal build it too: the SPIR-V writer gives explicit layout decorations only to types a non-Function, non-Private global reaches, so the ray-query intersection helper's Function variable is valid (`VUID-StandaloneSpirv-None-10684`); see `vendor/naga/REGIA-PATCHES.md`. A naga (and so wgpu) bump re-applies the patch on the new source. |
| ktx2 | 0.5 | asset, render, terrain | Container format for cooked textures. `regia_terrain` parses BCn blobs for hardware-sampled upload and builds a minimal KTX2 in the streaming round-trip tests. |
| rapier3d | 0.36 | physics, xtask | Physics. Uses `glamx` (glam 0.33) types. Feature `serde-serialize`. `cargo xtask smoke` replays two worlds for the determinism row. |
| rapier2d | 0.36 (Apache-2.0) | physics (feature `physics2d`) | 2D rigid bodies for the 2D toolkit (`regia_physics::physics2d`, specs/22 § T2.10). Same `glamx` 0.3 / glam 0.33.12 / nalgebra / parry 0.31 as rapier3d: `cargo tree -d -p regia_physics -F physics2d` lists no glam, glamx, nalgebra, simba or parry duplicate. Its `math::Vector` *is* glam `Vec2`. Off by default (`regia/physics2d`). |
| kira | 0.12.5 | audio | Audio engine (mixer tracks, effects, spatial, streaming) on cpal 0.18 + symphonia. **Vendored and patched** at `vendor/kira` (ADR-8830, MIT OR Apache-2.0): its cpal stream restart no longer panics when a device cannot be reopened; see `vendor/kira/REGIA-PATCHES.md`. A kira bump re-applies the patch on the new source. The workspace entry has `default-features = false` (ADR-12393): `regia_audio` and `regia_asset_pipeline` list the codec features they use, and `regia_audio` adds `cpal-realtime`/`cpal-realtime-dbus` on every target but Windows, where its stream threads' MMCSS registration goes through the patched `CpalBackendSettings::stream_thread_init` hook instead. |
| symphonia | 0.6.1 (MPL-2.0) | audio | Already in the tree through kira (same version; its codec features come from kira). A direct dependency of `regia_audio` since ADR-4922 for the bounded whole-file decoder (`SoundDecodeLimits`); `default-features = false`. |
| cpal | 0.18 | audio | Audio input streams for voice capture (M8); the output side arrives through kira. |
| audio_thread_priority | 0.35.1 (MPL-2.0, already in the lockfile through cpal) | audio (Windows only) | Registers each Windows audio stream thread with MMCSS on its first data callback and reverts the registration when the thread ends (`regia_audio::platform::windows_mmcss`, ADR-12393). `default-features = false`: the default `with_dbus` is Linux-only. |
| rustfft | 6.4 | audio | FFTs for binaural (HRTF) overlap-save convolution (`regia_audio::hrtf`, adapted from the MIT `hrtf` crate). Pure Rust, MIT OR Apache-2.0. |
| taffy | 0.14 | ui | Flexbox/grid layout. |
| cosmic-text | 0.19 | ui, asset_pipeline | Shaping, bidi, font fallback, rasterisation (swash). The cook's font subsetting shapes each distinct grapheme cluster of locale text with it to see which glyphs the text reaches (ADR-2697). |
| skrifa | 0.40 | asset_pipeline (and cli tests) | Reads fonts for the cook's font subsetting: `cmap`, `GSUB` lookups, outlines in tests (ADR-2697). The version cosmic-text 0.19 already pulls in, so no new crate in the graph. MIT OR Apache-2.0. |
| unicode-script | 0.5 | ui | `Script` values for implementing cosmic-text's `Fallback` trait with the bundled font families (same version cosmic-text uses; no new crate in the graph). |
| fluent-bundle, unic-langid | 0.16, 0.9 | ui | Localization (Project Fluent). |
| fluent-syntax | 0.12 (Apache-2.0 OR MIT) | ui | The Fluent parser fluent-bundle already builds; the localization validator, gather and pseudo tools read its AST (ADR-1466). |
| intl-memoizer | 0.5 (Apache-2.0 OR MIT) | ui | The memoizer fluent-bundle already builds (no new crate in the build); `loc_format`'s `NUMBER()`/`DATETIME()` result type implements `FluentType`, whose methods name it (ADR-2698). |
| lyon | 1.0.19 | quick | Fill and stroke tessellation (joins, caps, tolerance) for the quick draw layer's paths and outlines (`regia_quick`). MIT OR Apache-2.0; pure Rust (`lyon_tessellation`, `lyon_path`, `lyon_geom`, `euclid`, `float_next_after`, `arrayvec`), builds for Android. |
| num-traits | 0.2.19 | core | Generic scalar bounds of `regia_core::math::geom` (ported from nannou_core). Already in the lockfile through several crates. |
| gltf | 1.4 | pipeline, editor | glTF 2.0 import; the editor reads source glTF for the viewport's `MeshSource` resolver and the mesh viewer. `third_person` keeps it as a dev-dependency only, to check the cooked Fox skin against the source glTF (shipped games may not link `gltf`). Feature `extras` (ADR-1875): the importer accepts application vertex attributes (`_WIND`, `_WIND_PIVOT` of `docs/formats/plant-wind.md`); without it the parser rejects every `_NAME` semantic. |
| image | 0.25 | pipeline, editor, xtask | PNG/JPEG/HDR/EXR/TGA/BMP/WebP decode at import time (feature `webp`, for `EXT_texture_webp`, ADR-3016; it adds `image-webp`, MIT OR Apache-2.0, pure Rust); the editor decodes source textures for viewport materials and the texture viewer. `xtask golden-sheets` decodes blessed PNGs into review contact sheets. |
| intel_tex_2 | 0.5 | pipeline | BC1–7, BC6H encoders (ISPC kernels). **Verify Windows MSVC support in M4** (macOS arm64 when that port happens); fallback plan in `specs/12`. Vendored and patched at `vendor/intel_tex_2` (0.5.0, MIT/Apache-2.0, ADR-16069): x86_64 FreeBSD links the x86_64 Linux BC kernels. |
| ctt-astcenc | 0.6 | pipeline | Vendored ARM astcenc for ASTC KTX2 on Android cook (`intel_tex_2` ASTC path is unimplemented upstream). |
| meshopt | 0.6 | pipeline, editor | Vertex cache/overdraw/fetch optimisation, simplification (LODs), meshlets (M15d), the vertex and triangle decoders of `EXT_meshopt_compression` (ADR-3016); the editor's mesh viewer previews the cook's LOD chain with the same simplifier. |
| bevy_mikktspace | 1 | pipeline, render | MikkTSpace tangent generation (import and runtime fallback). |
| notify, walkdir | 8.2, 2.5 | asset (desktop), pipeline | File watching for hot reload (on FreeBSD only its trait and event types, ADR-16025); directory scans. |
| tiled | 0.16 (MIT) | pipeline | Tiled `.tmx`/`.tsx` import (specs/22 § T2.10), `default-features = false` (no zstd: zstd-compressed layers are rejected with an error). Pulls `quick-xml 0.31` beside the workspace's 0.41 (a duplicate recorded in `deny.toml`). `.tmj`/`.tsj` JSON maps are parsed by Regia Engine with serde. Forbidden in runtime crates (check-layers). |
| texture_packer | 0.30 (MIT) | pipeline | Skyline packing of sprite atlases at cook time (`.atlas.ron`, specs/22 § T2.10), `default-features = false`; uses the workspace `image 0.25`. Regia Engine composes the pages itself (trim, extrude). Forbidden in runtime crates (check-layers). |
| base64, flate2 | 0.22, 1 | pipeline; update (`flate2` only, pure-Rust `rust_backend`, ADR-14442) | Base64 and zlib/gzip tile data in Tiled JSON maps. Both already in the lockfile through `tiled`. `regia_update` inflates update archives with `flate2` as a workspace dependency on its default pure-Rust `rust_backend`. |
| ruzstd | 0.9.1 (MIT) | pipeline | Zstandard decoder for SPZ version 4 captures (ADR-16762): pure Rust, no C build step; its frame encoder writes test fixtures only. `twox-hash`, its only dependency, was already in the lockfile. SPZ versions 1 to 3 are gzip, read with `flate2`. No runtime crate depends on it. |
| resvg, usvg | 0.45.1 (Apache-2.0 OR MIT) | pipeline, xtask, `regia_style` (feature `egui`) | SVG import at cook time (ADR-3350): `usvg` builds the render tree from a document `roxmltree` has already parsed and checked, `resvg` draws it with `tiny-skia`. `default-features = false`: no `text`, no `system-fonts`, no `raster-images`, so the renderer reads no font, file or network resource. Forbidden in runtime crates (check-layers). `cargo xtask editor-icons` draws the editor's app icon set from its one SVG with the same renderer (ADR-20000). `regia_style` with its `egui` feature depends on `resvg` (usvg and tiny-skia through its re-exports) to rasterize the line icons at the drawn pixel size (ADR-16115, ADR-16640); only the editor turns that feature on. Pulls `svgtypes`, `simplecss`, `kurbo`, `data-url`, `imagesize` and similar small pure-Rust crates, all MIT or Apache-2.0. |
| tiny-skia, roxmltree | 0.11.4, 0.20 (BSD-3-Clause, MIT OR Apache-2.0) | pipeline | The pixmap and transform types the SVG import draws into, and the XML parse with a node limit and no DTD that runs before `usvg`. Both were already in the lockfile (winit's Wayland decorations, `fontconfig-parser`); one version of each. |
| tungstenite | 0.30 | agent | Agent-protocol WebSocket server on its own thread, loopback only, no TLS (ADR-014). |
| snow | 0.10.3 (Apache-2.0 OR MIT) | net | Noise Protocol Framework for transport encryption (ADR-1901, ADR-13670): `Noise_NX_25519_ChaChaPoly_BLAKE2s`. `default-features = false` with `use-chacha20poly1305`, `use-blake2`, `use-curve25519`, `use-getrandom` only; the `std` feature stays off because it names `ring/std` as a hard edge. Pulls `chacha20poly1305` 0.11, `chacha20` 0.10, `poly1305` 0.9, `blake2` 0.11, `curve25519-dalek` 5.1 (with `fiat-crypto` 0.3 on some targets), `cmov` 0.5, `ctutils` 0.4, `getrandom` 0.4, `subtle`, `zeroize`. Pure Rust; no `ring`, no AES. **Audit status:** `chacha20poly1305` documents an NCC Group audit; `snow` states it has had no formal audit, and `curve25519-dalek` and `blake2` document none. Open item for the pre-release security review. |
| semver | 1.0 (MIT OR Apache-2.0) | framework | Extension manifests: dependency version ranges and engine version bounds (`regia_framework::extension`, specs/57, ADR-1669). Already in the lockfile; now a workspace dependency. `toml` and `blake3` (both already workspace dependencies) join it in `regia_framework`. |
| png | 0.18 | agent, editor, asset pipeline, render, framework, regia_procgen, regia_vfx (dev), xtask, viewer (feature `tools`, dev), looks (dev: evidence stills) | PNG encoding of agent screenshots in dev builds and of `editor.capture_viewport`; the screenshot in a feedback bundle (`regia_framework::feedback`, shipped builds too); decoding a level's color-LUT strip (`regia_render::ColorLut`); 16-bit heightfield PNG encode/decode in `regia_terrain` tests; decal evidence PNGs in `regia_vfx` tests (`image` stays pipeline/test-only). `cargo xtask smoke` writes the GPU session's frame. |
| exr | 1.74.3 (BSD-3-Clause) | agent | OpenEXR writer of render-out: the scene-linear frames of `format: "exr"` and the EXR AOV files (depth, ids, motion; ADR-1521). Pure Rust, builds for Android; `default-features = false` (no rayon). Already in the lockfile through `image`'s `exr` importer feature, so no new crate enters the graph. `1.74.3` drops `pulp` (and its transitive `paste` edge) in favor of `multiversion` 0.8 (MIT OR Apache-2.0; ADR-16623). |
| rmcp | =3.12.0 (Apache-2.0) | cli | Official Rust MCP SDK for `regia mcp` (stdio). CLI only; security update in ADR-4855. Pinned `=3.12.0` with `default-features = false` (`base64`, `server`, `transport-io`, `macros`) to drop optional `chrono` (switching to `jiff` 1.1, MIT OR Unlicense, plus `unicode-normalization` 0.1, MIT OR Apache-2.0) while keeping `process-wrap` 10 (avoiding `process-wrap` 11's duplicate `nix` 0.32 and `windows` 0.101 crates; ADR-16623). |
| tokio | 1.53 | cli | Async runtime required by rmcp. CLI only; forbidden in runtime crates (ADR-014). |
| steamworks | 0.13 (resolves 0.13.1) | steam | Rust bindings over Valve's Steamworks SDK, behind `regia_steam`'s off-by-default `steamworks` feature, which a game turns on through the `regia` feature `steamworks` (ADR-14452) (desktop only; target-gated, Android builds it as a no-op). **The SDK and its redistributable are under Valve's Steamworks SDK Access Agreement, never committed**; builds with the feature need `STEAM_SDK_LOCATION` (`crates/regia_steam/README.md`). steamworks-sys vendors the SDK headers (excluded from its MIT/Apache licence) and pre-generated bindings; `cargo deny check` passes (declared `MIT / Apache-2.0`); the SDK itself ships only inside Steam depots via `regia package --steam`. RUSTSEC-2026-0121 is patched in 0.13.1 (the locked version). **Hosts that use `Steam::client()` must depend on the same `steamworks` 0.13.x** (one shared client; never `Client::init` in the host). |
| ureq (rustls) | 2.12 (MIT OR Apache-2.0) | crash, asset, update (through `regia_asset`'s `content-http`); `samples/product_viewer` (package download through the guarded connector, with webpki-roots 0.26; rcgen and rustls as dev-dependencies for its TLS test, ADR-2533) | Sync HTTP client for the opt-in `regia_crash` uploader's off-by-default `tls` feature (on through the `regia` feature `crash`, ADR-14452) (`default-features = false, features = ["tls"]` → rustls with the `ring` provider, no native-tls/openssl). Cross-compiles to Android. `http://` uploads use `regia_crash`'s dependency-free `std::net` transport instead; only `https://` pulls ureq. § 7, specs/21 § 5. Also `regia_asset`'s off-by-default `content-http` feature (forwarded as `regia/content-http`): `https://` content-chunk and manifest fetches, same configuration (specs/40 § 2.6, ADR-1585 (d), ADR-1876); its loopback TLS test uses the same `rustls` + `rcgen` dev-dependencies as `regia_crash`'s. `regia_update` reaches it through `regia_asset`'s `content-http` (update checks and artifact downloads, ADR-14791); no direct ureq edge. |
| crash-handler | 0.8 (MIT OR Apache-2.0, Embark Studios) | platform (Linux, Windows, Android, macOS) | Installs the native crash handlers (Linux signals SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGABRT/SIGTRAP; Windows unhandled-exception filter) behind `regia_platform::native_crash`, the one place with the `unsafe` call. Target-gated to Linux, Windows and (since v0.1.28, ADR-328) Android, where its `linux` module installs the signal handlers that write the in-process crash record, and (ADR-10151) macOS, where its Mach exception handler (task exception ports serviced on its own thread, plus a `SIGABRT` hook) writes the same record; licence unchanged. Pulls `crash-context` (MIT) and, on macOS, `mach2` 0.6 (BSD-2-Clause OR MIT OR Apache-2.0), both already in `Cargo.lock`. ADR-158. |
| minidumper | 0.11 (MIT OR Apache-2.0, Embark Studios) | framework (Linux, Windows) | The out-of-process crash monitor for native crash bundles (`feedback::native`): IPC client in the game, server in the monitor, which writes the dump with `minidump-writer` 0.13 (MIT). Pulls `uds`, `goblin`, `procfs-core`, `scroll` (all MIT or MIT/Apache). Target-gated to Linux and Windows (on Windows over an `AF_UNIX` socket file, dump by `MiniDumpWriteDump`). ADR-158. |
| minidump, minidump-processor, minidump-unwind | 0.27 (MIT, rust-minidump) | xtask | `cargo xtask minidump`: parse a native crash bundle's minidump and walk the crashing thread's stack (`minidump-processor` with `default-features = false`, no HTTP symbol server). **Dev tool only, never a runtime dependency.** Frames are resolved with binutils `addr2line` against `regia package`'s `symbols/<binary>.debug`. ADR-158. |
| goblin | 0.9.3 (MIT) | xtask | `cargo xtask binary-size` (ADR-3188) and `cargo xtask check-exports` (ADR-16623): reads ELF and PE section tables, dynamic exports, static symbol tables, and ELF symbol sizes. Features `std`, `elf32`, `elf64`, `pe32`, `pe64`, `endian_fd` only; dev tool, never a runtime dependency. Already in the lock through `minidump-writer`. |
| egui, egui-wgpu, egui-winit | 0.36.2 | editor; `samples/product_viewer` (egui, egui-wgpu: the Android option panel, without `default_fonts`, ADR-2533) | Editor UI. |
| egui_dock | 0.21 | editor | Dockable tabs. |
| egui-snarl | 0.12 | editor | Node graph widget (animation graphs, material graphs). |
| transform-gizmo-egui | 0.11 | editor | Translate/rotate/scale gizmos. Pulls **glam 0.32** internally — convert at the boundary via `[f32; N]` arrays; never let its glam types leak. |
| rfd | 0.17 | editor (desktop targets only) | Native file dialogs. A desktop-only target dependency of `regia_editor` (`cfg(not(target_os = "android"))`): rfd has no Android implementation of its dialog traits, so the Android workspace check compiles the editor with the no-op `FileDialog` of `regia_editor::file_dialog` (ADR-10356). |
| libloading | 0.9 | editor | Loading the game dylib. No further hot-reload crate: `subsecond` and `dioxus-devtools` are not added (ADR-015). |
| clap | 4.6 | cli | CLI parsing. |
| clap_complete | 4.6 (MIT OR Apache-2.0) | cli | `regia completions` (ADR-16920): writes the bash, zsh, fish, PowerShell and elvish scripts from the parser. From the clap repository and in step with `clap`; its only required dependency is `clap`. |
| syn, quote, proc-macro2 | 2, 1, 1 | macros, xtask | Derive macros. `cargo xtask api-snapshot` reads the stable crates' public items from source (ADR-1942). |
| image-compare, criterion | | tests | Golden images (SSIM + per-pixel), benchmarks. Property tests use hand-rolled deterministic generators and the `regia_test_utils::fuzz` / `regia_core::fuzz` mutators; the workspace `proptest` entry was removed in ADR-3388 (nothing referenced it). |
| unicode-segmentation | 1.13 | ui, asset_pipeline | Grapheme-cluster and word boundaries (UAX #29) for `TextInput` caret movement, deletion and word selection (ADR-336). Same version cosmic-text 0.19 already pulls in; no new crate in the graph. MIT OR Apache-2.0. |
| icu_segmenter | 2.3 (Unicode-3.0) | ui | UAX #14 class SA word segmentation (Thai, Lao, Khmer, Myanmar) for line breaking: `LineSegmenter::new_auto` with compiled dictionaries (Thai, Burmese, Lao+Khmer) and LSTM models, behind a 32-entry LRU in `regia_ui::line_break_sa` (ADR-3323). Adds ~420 KiB to x86_64, aarch64-android and wasm32 release binaries (measured on the test machine, ADR-3323). Default features (compiled_data + auto); no serde. |
| icu_normalizer | 2.3 (Unicode-3.0) | asset_pipeline | Canonical decomposition for on-demand font subsets: which accented characters a code point list can spell, so the glyphs the shaper composes them to are kept (`font_subset::plan_codepoints`, ADR-16755). Desktop tools only. `default-features = false` with `compiled_data`, as `url` already uses it: no new crate in the graph. |
| signal-hook | 0.3 (MIT OR Apache-2.0) | net, cli (Unix only) | SIGTERM / SIGINT / SIGHUP flags for the dedicated-server host (`regia_net::server_host::signals`, spec 76 § 5, ADR-1663) and SIGTERM forwarding in `regia server` (ADR-1886): the safe `flag` API only, `default-features = false` (no channel or iterator threads), target-gated `cfg(unix)`. Pulls `signal-hook-registry` (already in the lockfile) and `libc`. The same lane makes `regia_net` use the workspace `toml` for `server.toml`. |
| ash | 0.38 (the version wgpu-hal 30 resolves; no new crate in the graph) | dlss (Linux and Windows only) | Raw Vulkan handle and format types for the NGX calls in `regia_dlss` (ADR-2002). MIT OR Apache-2.0. |
| bindgen, cc | 0.73, 1 (build-dependencies, optional) | dlss (`regia_dlss` feature `sdk`, which `regia_render`'s `dlss` turns on) | Bindings to NVIDIA's NGX headers and a C file for their `static inline` helpers, generated only when `DLSS_SDK` names an SDK checkout at build time (else the crate builds as a stub). bindgen BSD-3-Clause (its `clang-sys` Apache-2.0, needs libclang only when it runs); cc MIT OR Apache-2.0. **The NVIDIA DLSS SDK (v310.9.1, NVIDIA RTX SDKs licence, owner-approved 10-12) is never committed**: its static `nvsdk_ngx` library is linked from `DLSS_SDK`, and the runtime `libnvidia-ngx-dlss.so.<version>` / `nvngx_dlss.dll` ships next to the executable (ADR-2002). |
| socket2 | 0.6 (MIT OR Apache-2.0) | cli | Not a direct dependency: tokio's `net` feature, which `regia_cli` turns on with `io-util` for `regia mcp --http` (ADR-2346), links it. CLI only; tokio stays out of runtime crates (ADR-014). |
| regex | 1.13 (MIT OR Apache-2.0; already locked through naga_oil, default features, no new crate in the graph) | configurator (`regia_configurator` feature `validate`, default on; a web player builds without it, ADR-2535) | The `pattern` and `patternProperties` keywords of the product viewer contract schemas (`regia_configurator::schema`, ADR-2480). ECMA-262 patterns are evaluated in the Rust `regex` dialect (no look-around or back-references); a schema whose pattern the crate does not accept is refused at compile time. |
| gltf, image, flate2, blake3, glam (existing workspace dependencies, no new crate in the graph) | 1.4, 0.25, 1, 1.8, 0.33 | viewer_pack (`gltf`, `image`, `flate2` only behind its desktop `cook` feature, enabled by cli), viewer_view (`glam`) | The product viewer (ADR-2540): `regia viewer pack` reads part-kit GLBs, re-encodes textures for the web (JPEG/PNG) and measures gzip sizes; packages carry BLAKE3 hashes. The runtime reader (web, Android) pulls only blake3, glam, serde_json. |
| ring | 0.17.14 (Apache-2.0 AND ISC; the version rustls already resolves, no new crate in the lock) | asset (`content-signing`, which `content-http` turns on), cli, update | Ed25519 (RFC 8032) for signed content manifests (ADR-2710): `UnparsedPublicKey::verify` in the game, `Ed25519KeyPair` key generation and signing in `regia assets keygen` / `regia assets sign`. `default-features = false, features = ["alloc", "std"]`. Builds C and assembly through `cc` (already true of every `content-http` and crash `tls` build, Android included). Chosen over `ed25519-dalek` (ADR-2138's proposal) because it is already in the graph. |
| ureq (rustls), rustls, rcgen | 2.12, 0.23 (dev), 0.14 (dev) | asset_pipeline | `https://` shared cook caches (ADR-2710): a new edge of the approved ureq row, same configuration (`ring` provider, web PKI roots), redirects off; `REGIA_SHARED_COOK_CACHE_AUTH` is sent as the `Authorization` header and never logged. `rustls` and `rcgen` are dev-dependencies for the loopback TLS test, the same pins as `regia_asset`'s and `regia_crash`'s. |
| regia_crash `tls` (ureq + rustls, existing rows, no new crate in the graph) | as above | cli, editor, regia (`crash`) | ADR-10631: opt-in log sharing with the Regia team posts scrubbed reports to `https://regiaengine.com/api/logs`, so `regia_cli` and `regia_editor` enable `regia_crash/tls` (`ring` provider, web PKI roots, redirects off). For games, ADR-14452: the `regia` feature `crash` (off by default) turns `regia_crash/tls` on so a game's own `https://` crash endpoint works; a game without `crash` has no ureq or rustls, and no game calls the relay. ureq and webpki-roots are target-gated off wasm32 (no sockets; `ring` does not build for wasm32-unknown-unknown), so `crash` builds there and `https://` is refused. |
| roxmltree | 0.20 (MIT OR Apache-2.0) | asset_pipeline | MaterialX (`.mtlx`) import (ADR-3341): a read-only DOM XML parser with no dependencies, DTDs refused and a node limit set (`ParsingOptions`). Already in the lockfile through fontconfig-parser, so no new crate is downloaded. Forbidden in runtime crates (check-layers). |
| sha2 | 0.11.1 (MIT OR Apache-2.0) | cli (transitive) | SHA-256 dependency of rmcp 3.9; ADR-4855 security update. |
| ureq, ufbx, openusd, resvg + usvg + tiny-skia, vorbis_rs + kira (existing rows, no new crate in the graph) | as above | asset_pipeline (optional, all in `default`) | ADR-7972: each is a `regia_asset_pipeline` feature, on by default so the editor and CLI build as before: `http_cache` = ureq (and through it rustls + ring), `fbx_import` = ufbx, `usd_import` = openusd, `svg_import` = resvg, usvg, tiny-skia, `audio_transcode` = vorbis_rs, kira. `rustls` and `rcgen` are dev-dependencies only. A player that cooks glTF at run time writes `default-features = false`; `cargo xtask check-layers` keeps that tree (resolved for the crate alone) free of ureq, rustls, rcgen, ring, ufbx, openusd, resvg, usvg and vorbis_rs. |
| windows | 0.62 (MIT OR Apache-2.0; the version and feature `Win32_Graphics_Direct3D12` wgpu-hal 30 already uses, `default-features = false`; no new crate in the graph) | dlss (Windows only) | The D3D12 path of `regia_dlss` (ADR-10168): the `ID3D12Device`, queue, fence, command allocators and lists that NGX's D3D12 entry points take, called on the interfaces wgpu-hal's D3D12 backend returns. |
| openxr | 0.22.0 (MIT OR Apache-2.0) | xr (`regia_xr` feature `openxr-loader`, default off, desktop only) | Dynamic OpenXR loader (`features = ["loaded"]`, which pulls `libloading` 0.9 already in the workspace). Never `linked` or `static`. Not built for Android. ADR-10428. |
| objc2-game-controller (new), objc2, objc2-foundation, objc2-avf-audio, block2 | 0.3, 0.6, 0.3, 0.3, 0.6 (MIT OR Apache-2.0, as the rest of the objc2 family; only `objc2-game-controller` is new to the tree: the others come through winit 0.30 and cpal 0.18 on Apple targets) | input (ios), audio (ios) | iOS only (ADR-10925, spec 140 § 6.3, § 6.4): `regia_input`'s GameController backend reads `GCController` / `GCExtendedGamepad` (gilrs has no iOS backend); `regia_audio` sets the `AVAudioSession` category and observes interruptions (cpal sets no category). Features are listed in the workspace `Cargo.toml` (no default features). |
| wgpu-hal | 30.0.1 (MIT OR Apache-2.0, used under MIT; the version wgpu 30 resolves, no new crate in the graph) | render (through wgpu and wgpu-core; also a direct non-wasm32 dependency of `regia_render`, read only by its `build.rs`, ADR-12561) | **Vendored and patched** at `vendor/wgpu-hal` (ADR-10973, ADR-11044), the crates.io 30.0.1 archive wired through `[patch.crates-io]`: a bounded disk cache of the DX12 shader compiler's output (DXIL/DXBC), keyed by adapter and driver, compiler build, flags, target, entry point and HLSL text, so a warm DX12 launch does not run DXC again; see `vendor/wgpu-hal/REGIA-PATCHES.md`. GPU/UI coupling group (§ 2): at the next wgpu bump the patch is upstreamed or dropped, not re-applied (ADR-11044 § 4). The archive's four GLSL programs are Rust constants (AGENTS.md rule 2). The copy declares `links = "regia_wgpu_hal"` and prints `cargo:api=1`, so `regia_render`'s build script sees `DEP_REGIA_WGPU_HAL_API` only when the vendored copy is in the build; a game whose root `Cargo.toml` lacks the engine's `[patch.crates-io]` builds upstream wgpu-hal and `regia_render` compiles without the calls into the patched API (ADR-12561). |
| web-time | 1.1.0 (MIT OR Apache-2.0; already in the lockfile through winit and quinn, no new crate in the graph) | core (wasm32 only) | The browser `Instant` behind `regia_core::clock` (spec 141 § 4, ADR-11334): `performance.now()` on wasm32, a plain re-export of `std::time::Instant` elsewhere, so native code sees no change. Pure Rust. |
| wasm-bindgen, wasm-bindgen-futures, js-sys, web-sys; uuid `js`, bevy_reflect `web` (existing rows and features, no new crate in the graph) | as above | web_game (wasm32 only); core (`uuid/js`), ecs (`bevy_reflect/web`), both wasm32 only | The browser game host (`regia_web_game`, ADR-11334): async startup/teardown exports, `requestAnimationFrame`, browser timers. `uuid`'s `js` feature draws v4 ids from `crypto.getRandomValues`; `bevy_reflect`'s `web` feature turns on `bevy_platform/web` (its `Instant` through `web-time`). Target-scoped, so no native build sees them. |
| chacha20poly1305, zeroize, getrandom | 0.11.0, 1.9.1, 0.3.4 (Apache-2.0 OR MIT; the versions `snow` already resolves, no new crate in the graph) | asset, asset_pipeline | Sealed paks (ADR-13430): XChaCha20-Poly1305 over 64 KiB chunks of a packaged `.fpak` when a build profile sets `encrypt_content`, wiping of the content key and its hex text on drop, and the OS random source for a new project content key (`regia_asset_pipeline::content_key`). `default-features = false` on all three; `zeroize` adds `alloc` (wiping a `String`); `chacha20poly1305` needs neither `getrandom` nor `alloc` (the in-place detached API, synthetic nonces). Pure Rust, no C. **Audit status:** `chacha20poly1305` documents an NCC Group audit (the § 1 `snow` row); `zeroize` and `getrandom` document none. |
| tar (new), filetime (new) | 0.4.46, 0.2 (MIT OR Apache-2.0) | update | `.tar.gz` update archives (`regia_update::archive`, ADR-14442), read only: names, types, sizes and modes are taken from the headers and the files are written by `regia_update` itself, never through `tar::Entry::unpack`. `default-features = false` drops `xattr`; `filetime` comes with `tar` and is not called. Pure Rust (`libc` on Unix and `windows-sys` on Windows are already in the graph). |
| flate2, ring, semver, serde_json, serde (existing rows, no new crate in the graph) | 1, 0.17.14, 1, 1 | update | `regia_update` (ADR-14442): `flate2` (workspace dependency, default `rust_backend`: miniz_oxide, no C) inflates `.tar.gz` and zip deflate entries; `ring` verifies the Ed25519 manifest signature and hashes archives with SHA-256 (`ring::digest`, so no `sha2` edge); `semver` orders releases by precedence; `serde` (derive, feature `github` only, ADR-14791) reads the GitHub release list into fixed types, never a `serde_json::Value`. |
| regia_web_bridge (workspace; MPL-2.0) and existing png, tungstenite, uuid, serde, serde_json, tracing, wasm-bindgen, js-sys, web-sys | workspace version; existing external pins above | agent, cli; browser development hosts | Development browser agent bridge (ADR-11328, ADR-12451): native CDP/WebDriver transport, browser facade and shipping audit. All external crates were already in the lock; native socket/token dependencies are excluded on wasm32, and the JavaScript facade is opt-in. |
| semver (existing) | 1.0 (MIT OR Apache-2.0) | editor | `regia_editor` parses `[requires] regia` ranges on editor-tool manifests (ADR-15361). No new crate. |
| minisign-verify (new) | 0.2.5 (MIT; no dependencies) | update, cli (through `regia_update`) | Verifies the minisign signature of a release's `SHA256SUMS` (`regia_update::sums`, ADR-15344): prehashed Ed25519 over BLAKE2b-512, plus the global signature over the trusted comment; the legacy non-prehashed mode is refused by passing `allow_legacy = false`. Pure Rust (edition 2018) with its own small Ed25519 verifier and BLAKE2b; verification only, no key generation. Its byte-order helpers (`crypto/cryptoutil.rs`) hold five small `unsafe` pointer-copy blocks that the hash and curve code call; the rest of the crate has none (`base64.rs` forbids it). Chosen over writing the format by hand on `ring` (ring has no BLAKE2b) and over a full minisign crate (signing, password-protected secret keys and `scrypt` the engine must never need). **Audit status:** no formal audit is documented; open item for the pre-release security review, beside `snow`'s. The key id is read from the signature by `regia_update` itself (the crate does not expose it). |
| blake2 (existing, through `snow`; no new crate in the graph) | 0.11 (MIT OR Apache-2.0) | update (feature `test-support` and dev only) | BLAKE2b-512 prehash for `regia_update::sums::test_signer`, the throwaway minisign signer tests use (ADR-15344); `default-features = false`. Not in any shipping build: the feature is off by default and only test builds and `regia_cli`'s dev-dependency turn it on. |
| rustls-webpki, rustls-pki-types, x509-parser (existing in the lock; no new crate in the graph) | 0.103 (ISC), 1.15 (MIT OR Apache-2.0), 0.18 (MIT OR Apache-2.0) | pins | The offline sigstore check of the pinned digest list (`regia_pins::sigstore`, ADR-16774): `rustls-webpki` (feature `ring`) validates the signing certificate's chain to the pinned authority at the logged time with the code-signing purpose; `x509-parser` reads its validity, subject alternative name and issuer extension; `rustls-pki-types` names the certificate, time and algorithm types the `rustls-webpki` API takes. `ring` checks the P-256 and SHA-256 parts, `base64` and `serde_json` read the bundle. Chosen over the `sigstore` crate family, which brings an HTTP client, a TUF client and an async runtime an offline build check does not use. Build-time and tool use only: no runtime crate depends on `regia_pins`. **Audit status:** the crates were already in the graph through the TLS and QUIC stack; the verifier itself has no outside audit, open item for the pre-release security review. |
| rcgen (existing; no new crate in the graph) | 0.14 (MIT OR Apache-2.0) | pins (dev only) | Throwaway certificate authorities for the tests of `regia_pins`: signed, wrong-root and expired cases are made at test time, so no key or certificate is committed (ADR-16774). |
| tract-onnx (new) | 0.23.12 (MIT OR Apache-2.0), `default-features = false` | asset_pipeline (`mocap_detector`, default off; the editor forwards it under the same name) | Runs the 2D keypoint network of the video capture import on the CPU (ADR-17670). Rust; its `tract-linalg` part assembles its own matrix kernels in the build script with `cc`, so a build with the feature needs a C compiler for the assembler. No C or C++ inference library. Editor and tools only: `cargo xtask check-layers` keeps it out of `regia_asset_pipeline --no-default-features`. |
| ring (existing row, no new crate in the graph) | as above | asset_pipeline (`video_mocap`, in `default`) | SHA-256 of network weight files against the pins of the weights manifest (ADR-17670). |

### Added in later milestones (not in the skeleton yet)

| Crate | Milestone | Notes |
|---|---|---|
| cargo-ndk (tool, `cargo install`) | M1 | Android builds. |
| cargo-llvm-cov 0.9 (tool, `cargo install --locked`; Apache-2.0 OR MIT) | ADR-2705 | `cargo xtask coverage`: measured line and function coverage of named crates. A tool, never a crate dependency; installed privately (`CARGO_INSTALL_ROOT=<tools>`) with the `llvm-tools-preview` rustup component in a private `RUSTUP_HOME`. |
| cargo-fuzz (tool, `cargo install --locked`, MIT OR Apache-2.0) and a nightly toolchain with `rust-src`, `llvm-tools-preview` | spec 97 § 10 (ADR-2723) | Tools, not dependencies: `cargo xtask fuzz` and `crates/regia_media/fuzz` only. The `fuzz/` crate's own `libfuzzer-sys` (MIT OR Apache-2.0 OR NCSA) sits outside the workspace, so it never reaches a build of the engine or `cargo deny`. |
| winresource | M16 (built: ADR-2645) | Windows exe icon/version resources. **0.1.34, MIT**, a `[build-dependencies]` entry of the generated game crates (the templates' `launcher/build.rs`, the quick crate's `build.rs`, the net game's `client/build.rs`) and, since ADR-20000, of `regia_editor` alone among engine crates (its `build.rs` embeds the editor's icon and version info into `regia-editor.exe` on Windows targets only, `default-features = false`, so without `toml`; no runtime crate links it): pulls `toml` 1.x (MIT OR Apache-2.0) and `version_check` (MIT OR Apache-2.0). The same build script uses `png` 0.18 and `toml` 1 (`std`, `parse`) to read `Regia.toml` and write the ICO; `regia_templates` has them as dev-dependencies to test that script. Needs `rc.exe` (Windows SDK) or `llvm-rc` (cross builds; `RC_PATH` overrides); without one the build warns and ships no resources. |
| ufbx | T2 (FBX import) | C-backed; pipeline only. |
| quinn 0.11.12 (MIT OR Apache-2.0) | T2 networking, feature `net-quic` on `regia_net` (off by default) | RFC 9221 datagrams on one loopback connection. Only new direct dependency; `default-features = false`, `rustls-ring` and `runtime-smol` only. The re-exported rustls provider creates the in-process Ed25519 certificate. No certificate generator, public CA store or platform verifier. Quinn drives its protocol tasks on Smol; Regia keeps its reliability and session crypto. The existing transitive async-executor lock entry is patched from yanked 1.14.0 to 1.14.1 (MIT OR Apache-2.0). See ADR-3970. |
| rerecast / landmass | T2 navigation | **Not used; reference only.** `rerecast` 1.0.0 (2026-11-15) is on glam 0.33, the workspace version, so the coupling no longer rules it out; `landmass` was on glam 0.30 when last checked. `regia_nav` already ports Recast & Detour (zlib, ADR-1484) and implements the Recast-style pipeline in-house, so neither crate is added; see `docs/provenance.md`. |
| bvh | T2 lightmap baker | |
| cargo-mutants 27.1 (tool, `cargo install --locked`; MIT) | ADR-3389 | `cargo xtask mutants`: mutation testing of named crates (`docs/06` § 20). A tool, never a crate dependency; installed privately (`CARGO_INSTALL_ROOT=<repo>/tools`). |
| wasm-bindgen-cli 0.2.129 (official release binary; MIT OR Apache-2.0), Chrome for Testing headless shell 158 and Firefox 161 (tools, privately, never committed) | spec 141 § 12 (ADR-11334) | Browser checks of `regia_web_game`: `wasm-bindgen --target web` of the module (the CLI must equal the `wasm-bindgen` crate pin) and the headless browsers `tests/browser_web_game.rs` drives (`REGIA_WEB_GAME_CHROME`, `REGIA_WEB_GAME_FIREFOX`, `REGIA_WEB_GAME_PKG`). Not installed system-wide; a lane keeps them in its own tools directory. |

## 2. Version coupling groups

Upgrade these **together**, in one PR, never individually:

1. **GPU/UI group:** `wgpu`, `naga_oil`, `egui`, `egui-wgpu`, `egui-winit`, `egui_dock`,
   `egui-snarl`, `transform-gizmo-egui`, `winit`, and the egui add-ons `egui_extras`, `egui_plot`,
   `egui_kittest` (§ 2a). Rule: pick the newest egui-wgpu; it dictates wgpu and winit. Each egui add-on
   moves to the release built on the new egui (`egui_plot`'s version number runs one minor ahead of
   egui's).
2. **Math/ECS group:** `glam`, `bevy_ecs`, `bevy_reflect`, `bevy_tasks`, `bevy_state`, `rapier3d`, `rapier2d`, `kira`. Rule: glam
   must resolve to exactly one 0.x version in `cargo tree -i glam` for runtime crates.

## 2a. Shared editor UI libraries (ADR-14639)

One `[workspace.dependencies]` entry each, so every editor panel that needs a table, a plot, a graph
algorithm or a UI test takes the same pin (`foo = { workspace = true }`, adding features on its own
line). A `[workspace.dependencies]` entry is not in `Cargo.lock` until a member uses it: when this
section was written only `egui_kittest` (with `kittest` 0.4.0) was locked. The other seven were
resolved (not yet compiled) in a scratch copy with all eight added to `regia_editor`: one `egui`, `wgpu`
and `winit` version; the only new second versions are `hashbrown` 0.15 and `foldhash` 0.1 (from
`petgraph` 0.8); `cargo deny` bans, licences and sources pass. The editor-only crates are runtime-forbidden in `cargo xtask check-layers` (the `egui` name prefix, plus
`mdns-sd` and `opener` by name).

| Crate | Pin (licence) | Layer | Why | Used by (planned) |
|---|---|---|---|---|
| egui_extras | 0.36.2 (MIT OR Apache-2.0), `default-features = false` | editor | `TableBuilder` / `StripBuilder`: tables that draw only their visible rows. The image and file loaders stay off. GPU/UI coupling group (§ 2). | Profiler range table and timeline, log-count CSV view, call trees, the test runner, mesh stats columns, outliner and content-browser columns |
| egui_plot | 0.37.0 (MIT OR Apache-2.0) | editor | Line, bar and box plots. 0.37 is the release built on egui 0.36. GPU/UI coupling group (§ 2). | Profiler monitor graphs, remote profiling, audio meters, net bandwidth |
| egui_kittest | 0.36.2 (MIT OR Apache-2.0), no features | editor, **dev-dependency only** | Drives an egui panel in a test and finds widgets through the AccessKit tree ([Writing editor UI tests](../book/agents/editor-ui-tests.md)). Its `wgpu` and `snapshot` features (image snapshots, which need blessed goldens) stay off; with them on it still resolves to the workspace's wgpu 30. Pulls `kittest` 0.4.0 (MIT OR Apache-2.0). | `regia_editor` tests (`tests/kittest_play_toolbar.rs`); every editor panel's "done when" test |
| petgraph | 0.8 (MIT OR Apache-2.0), `default-features = false`, `std` + `stable_graph` | editor | Topological sort and longest path on a DAG; `StableGraph` keeps indices across removals. Brings `hashbrown` 0.15 beside the workspace's newer one. | Graph auto-arrange (layering) and `regia_editor::task_graph` (critical path, layering) |
| csv | 1.4 (Unlicense OR MIT) | editor, tools | RFC 4180 CSV writing with correct quoting. | CSV export of tables and log counts |
| opener | 0.9 (MIT OR Apache-2.0), feature `reveal` | editor (desktop) | Open a file or URL with the OS handler; `reveal` selects a file in the file manager (D-Bus `org.freedesktop.FileManager1` through the already-locked `zbus` on Linux, `windows-sys` 0.61 on Windows). | "Reveal in file manager" / "open in terminal" menu items |
| mdns-sd | 0.22.1 (Apache-2.0 OR MIT), `default-features = false` | editor (desktop) | mDNS / DNS-SD service announcement and browsing on the LAN, pure Rust (`flume`, `socket2`, `if-addrs`). The `async` and `logging` features stay off. | LAN discovery of co-editing sessions (COL-05) |
| ebur128 | 0.1.11 (MIT) | any (runtime-safe) | EBU R128 / ITU-R BS.1770 loudness: momentary, short-term and integrated LUFS, true peak. Pure Rust with no build-time C (the `cc` build only runs under its test-only `c-tests` feature, which stays off) and no system library, so `regia_audio` may use it as well as the editor. Its interpolator uses a few `unsafe` blocks (unchecked indexing, `align_to` on sample frames). | Audio loudness meters (PRF-18) |
| qrcode | 0.14.1 (MIT OR Apache-2.0), `default-features = false` | runtime (`regia_handoff`) | QR symbols for the pairing URI. The `image` feature stays off; the crate paints RGBA from the module grid itself. | Pairing QR (ADR-16512) |
| if-addrs | 0.15 (MIT OR BSD-3-Clause) | runtime (`regia_handoff`; also pulled by `mdns-sd`) | Enumerate IPv4 addresses placed in the pairing URI. Same 0.15 line `mdns-sd` already requires. | Pairing URI addresses (ADR-16512) |

`regia_handoff` may depend on `mdns-sd` as the LAN fallback when no address in the QR answers (ADR-16512). Other runtime crates still may not: `mdns-sd` stays on the runtime-forbidden list, with that one named edge.

## 3. Upgrade policy

- Dependencies are upgraded deliberately, at most once per milestone, as a dedicated task with its own
  commit, after all tests pass on the old versions.
- `cargo update` (semver-compatible) is allowed any time; CI runs with the committed `Cargo.lock`.
- Never re-export a dependency's types in Regia Engine's public API unless the facade crate is the designated
  owner (`regia_ecs` for bevy types, `regia_core::math` for glam, `regia_render` for the subset of
  wgpu types advanced users need). This keeps future replacement possible.

## 4. Licence policy (`deny.toml`, created in M0)

Allowed: MIT, Apache-2.0, Apache-2.0 WITH LLVM-exception, BSD-2-Clause, BSD-3-Clause, Zlib, ISC,
Unicode-3.0, CC0-1.0, BSL-1.0, MPL-2.0 (file-level copyleft; acceptable only as an unmodified dependency, § 4f),
OFL-1.1 (fonts only), Ubuntu-font-1.0 (only for `epaint_default_fonts`, which egui pulls into the editor —
it is already in the skeleton's lockfile, so `deny.toml` needs this exception from the start),
CDLA-Permissive-2.0 (only for `webpki-roots`, the CA root list behind `regia_crash/tls`; ADR-1378; exception confirmed by the owner 2026-11-08: "mozilla is fine").
Unlicense (ADR-14637, the alpha-reuse licence list). BSL-1.0 above is the Boost Software License; the Business Source License (BUSL-1.1) is not allowed.
Denied: GPL, LGPL, AGPL, SSPL, any "non-commercial" licence. Also enforce:
no duplicate major versions of the coupling groups above in runtime crates; advisories database check.
`deny.toml` checks the graph with **every feature on** (`[graph] all-features = true`, ADR-1378): an
off-by-default feature ships as soon as a game enables it, so its dependencies get the same advisory and licence
checks as the default build. Dev-dependencies stay out of the gate (they never ship); the audit below covers them.

Ported source code is not a dependency and is not in `deny.toml`'s graph: each ported file carries its notice and
is listed in `docs/ported-sources.toml` (rendered into `THIRD_PARTY_NOTICES.md`). `regia_nav::tile_cache` and
`regia_nav::crowd` are ported from Recast & Detour (zlib, commit 9f4ce64458; ADR-1484); no crate was added.

### 4b. Advisory audit (2026-10-22, ADR-1378)

Run with cargo-deny 0.20.2 against the RustSec database of 2026-10-22, twice: the gate's `deny.toml`, and a strict
copy (all features, dev-dependencies included, the macOS targets added, no ignores). Every finding:

| Advisory | Crate (locked) | Reached through | Status |
|---|---|---|---|
| RUSTSEC-2026-0346, -0347, -0348, -0349 (vulnerabilities) | rustls 0.23.45 | `regia_crash/tls` (ureq), and `regia_crash`'s TLS test (dev) | **Fixed**: `cargo update` to 0.23.46. The gate missed them: `tls` is off by default and `deny.toml` checked default features only |
| RUSTSEC-2026-0382 (vulnerability) | rustls-webpki 0.103.15 | same | **Fixed**: 0.103.16 |
| RUSTSEC-2026-0381 (vulnerability) | webpki-roots 1.0.9 (via the 0.26.11 shim) | `regia_crash/tls` | **Fixed**: 1.0.10 drops the distrusted emSign root |
| RUSTSEC-2026-0194, -0195 (vulnerabilities) | quick-xml 0.31.0 | tiled 0.16 (Tiled importer, pipeline only) | Ignored with its ADR; tiled 0.16.0 is still the latest release. Input limits in `regia_asset_pipeline::tiled_import` |
| RUSTSEC-2024-0436 (unmaintained) | paste 1.0.15 | proc-macro via egui_dock (editor) and exr (importers; render-out EXR in `regia_agent`, ADR-1521) | Ignored; no maintained release; a proc-macro, so no runtime code |
| RUSTSEC-2026-0192 (unmaintained) | ttf-parser 0.25.1 | cosmic-text/fontdb (runtime UI), ab_glyph (Wayland decorations) | Ignored; 0.25.1 is the latest release; parses only fonts the project ships. The old "review in M7" note is replaced by a dated review |
| RUSTSEC-2026-0370, -0371, -0372 (unmaintained, informational) | zvariant 5.15.1, zbus_names 4.3.5, zvariant_derive 5.15.1 | zbus 5 → atspi 0.29 → `accesskit_unix` 0.21 (`accesskit` feature, off by default, ADR-1998) | Ignored: merged into zbus 6.0 as modules, not vulnerabilities; no `accesskit_unix` for accesskit 0.24 (the core egui 0.36 locks) is on zbus 6. Drop with the GPU/UI group bump that moves AccessKit |

Licences with every feature on: one new licence, CDLA-Permissive-2.0 (`webpki-roots` 0.26.11 and 1.0.10, Mozilla's
CA list as data). § 7 recorded it as MPL-2.0, which was true of older releases. It is a permissive data licence with
no copyleft; `deny.toml` allows it for that crate only. **Owner confirmed** this exception ("mozilla is fine", 2026-11-08; ADR-1378).
Bans and sources: clean with every feature on. Yanked crates: none.

How to repeat: `cargo deny --locked check` (the gate's view), then the strict view with a copy of `deny.toml` that
sets `exclude-dev = false`, clears `[advisories] ignore` and adds `aarch64-apple-darwin`:
`cargo deny --all-features --config <copy> check advisories`. Every finding of the strict run must be fixed or named
in the table above.

### 4d. Dependency audit since v0.2.4 (2026-11-01, ADR-2052)

Method: `Cargo.lock` of tag `v0.2.4` against the lock at `4306ead36` (v0.2.10 line); `cargo metadata --all-features` for
licences and the crates that pull each addition; `cargo deny check` (cargo-deny 0.20.2, RustSec database of 2026-11-01)
with the gate's `deny.toml`; and the strict view of § 4b (all features, dev-dependencies in, macOS target added, no
ignores). 810 → 913 `[[package]]` entries; nothing was removed. Results:

- **Licences, bans, sources:** `cargo deny check` is clean (`advisories ok, bans ok, licenses ok, sources ok`). Every
  addition is MIT, Apache-2.0, BSD-2/3-Clause or a dual of those (`fiat-crypto`: MIT OR Apache-2.0 OR BSD-1-Clause).
  The one non-registry source is `rav1d` (git, allowed in `deny.toml`).
- **Advisories:** the strict run reports exactly the seven ignored advisories of § 4b and no new one. The additions
  carry no advisory.
- **Yanked:** none (`yanked = "deny"` is on and passes against the sparse index).
- **Dependency bumps proposed:** none. The only ignores that could move are waiting on upstream (tiled for quick-xml,
  accesskit for zbus 6); ADR-2052 records that.

New crates, by the feature that reaches them (every row is already described in § 1 or § 7; this table is the audit view):

| Feature (default?) | Crates added (version) | Licence | Unsafe / native code | Notes |
|---|---|---|---|---|
| `regia_net` (default network): `snow` | snow 0.10.0, chacha20poly1305 0.10.1, chacha20 0.9.1, poly1305 0.8.0, blake2 0.10.6, curve25519-dalek 4.1.3 (+ `-derive`), fiat-crypto 0.2.9, aead, cipher, inout, universal-hash, digest 0.10.7, block-buffer 0.10.4, crypto-common 0.1.7, generic-array 0.14.7, cpufeatures 0.2.17, opaque-debug | MIT/Apache-2.0; curve25519-dalek BSD-3-Clause | RustCrypto and dalek use limited `unsafe` (SIMD backends, `cpufeatures` CPUID, `generic-array` transmutes); no C | Unaudited as a set apart from chacha20poly1305 (§ 1 `snow` row). Owner item for the pre-release security review. Pure Rust: no `ring`. |
| `regia_cli`, `regia_net`: `signal-hook` | signal-hook 0.3.18 | Apache-2.0/MIT | Signal handlers (`unsafe` by nature), small | Unix only. |
| `regia_procgen`: `i_overlay` | i_overlay 9.1.0, i_float 5.0.0, i_shape 5.0.0, i_tree 0.20.0, i_key_sort 0.12.0 | MIT / MIT OR Apache-2.0 | Safe Rust apart from small index tricks; single-author | Integer-grid API only; multithreading off. |
| `regia_render`: `libm` | libm 0.2.16 (already in the tree via i_float) | MIT OR Apache-2.0 | Pure-Rust port of musl's math library, safe, no `build.rs`, no system library | Software `f32` transcendentals (`soft_math`) for outputs that must be bit-identical on every OS: the CPU sun, atmosphere LUTs, `display_radiance` and the glass crack pages (audit G render5 determinism, ADR-4781). `f32::sqrt` stays the builtin (IEEE correctly rounded). |
| `lua` (off): `regia_script_lua` | mlua 0.12.2, mlua-sys 0.13.0, lua-src 551.0.2, luajit-src 210.7.4, bstr 1.13.1, which 8.0.6 (lock-only for luajit) | MIT | **FFI plus bundled C** (Lua 5.1.5 built by `cc`); `mlua` wraps it safely, `mlua-sys` is raw | Highest-risk addition: a script VM. Sandbox policy lives in `regia_script_lua`. `luajit-src` and `which` are locked, never compiled. |
| `media-codecs` (off): `rav1d`, `unsafe-libopus`, `lewton` | rav1d 1.1.1 (git `2e7216c2`), av-data, atomig, strum 0.27, assert_matches, to_method, nasm-rs (build only, not invoked), unsafe-libopus 0.2.0, lewton 0.10.2 | BSD-2-Clause, BSD-3-Clause, MIT, CC0-1.0 | **Unsafe-heavy by design:** `rav1d` is a port of dav1d with `unsafe` and aarch64 assembly; `unsafe-libopus` is c2rust output (the whole codec is `unsafe`). `lewton` is safe. | Decoders for untrusted media: ADR-1593 allows this class. Fuzz targets and the panic guard are in `regia_media`. `rav1d` is a git pin; move to a crates.io release when 1.1.1 is published. |
| `voice-denoise-rnn` (off): `nnnoiseless` | nnnoiseless 0.5.2, easyfft 0.4.2, realfft 3.5.1, generic_singleton 0.5.3, anymap3 1.1.0, array-init 2.1.0 (rustfft, num-complex, once_cell and parking_lot are already in the tree) | BSD-3-Clause (nnnoiseless and its weights), MIT, MIT OR Apache-2.0, BlueOak-1.0.0 OR MIT OR Apache-2.0 (anymap3) | Rust with small `unsafe` blocks, no `build.rs`, no system library. `easyfft` calls `unwrap_unchecked` on a transform that fails on non-finite input, so `regia_audio` replaces non-finite samples before the network (ADR-16837) | Local microphone audio only; never fed network data or simulation state. |
| `accesskit` (off): `regia_platform`, `regia_ui` | accesskit_unix 0.21.1, accesskit_windows 0.32.1, accesskit_macos 0.26.3, accesskit_atspi_common 0.18.1, accesskit_consumer 0.35/0.36/0.38, atspi 0.29, atspi-common, atspi-proxies, zbus 5.19.0 (+ names, lockstep, xml, macros), zvariant 5.15.1 (+ derive, utils), zcheapstr, endi, async-io/lock/process/signal/broadcast/recursion, blocking, piper, ordered-stream, uds_windows, enumflags2, serde_repr, phf 0.13, siphasher, memoffset, tempfile 3.27, glob | MIT / Apache-2.0 | `zbus` is `#![forbid(unsafe_code)]`-style safe except its socket layer; `async-io` and `async-signal` use `unsafe` for polling and signals | Three RUSTSEC "unmaintained" notices (zvariant, zbus_names, zvariant_derive), ignored with ADR-1998. Drop when AccessKit moves to zbus 6. |
| `regia_dlss` (off, build time): `bindgen` | bindgen 0.73.2 (features `logging`, `runtime`; `prettyplease` off), clang-sys 1.9.1, cexpr, glob | BSD-3-Clause / Apache-2.0 / MIT | Build-time only; links libclang | Needs libclang on the build host. Not in shipped binaries. `prettyplease` is off so bindgen is not compiled against a different syn major than prettyplease 0.3 (ADR-15272). SDK build scripts use rustfmt, bindgen's default formatter. |
| `media-encode` (off; on in `regia_cli`): `rav1e` | rav1e 0.8.1, v_frame 0.3.9, av1-grain 0.2.5, av-scenechange 0.14.1, y4m 0.8.0, bitstream-io 4.10.0, aligned-vec 0.6.4, aligned 0.4.3, as-slice 0.2.1, equator 0.4.2 (+ `-macro`), maybe-rayon 0.1.1, simd_helpers 0.1.0, arg_enum_proc_macro 0.3.4, noop_proc_macro 0.3.0, new_debug_unreachable 1.0.6, pastey 0.1.1, no_std_io2 0.9.4, nom 8.0.0, built 0.8.1 (build); lock-only under cfg(fuzzing): arbitrary 1.5.0, libfuzzer-sys 0.4.13, interpolate_name 0.2.4, rand 0.9.5, rand_chacha 0.9.0, rand_core 0.9.5, ppv-lite86 0.2.21 | BSD-2-Clause (rav1e, v_frame, av1-grain), MIT, MIT OR Apache-2.0 | Rust with `unsafe` in its SIMD and frame code; no C compiled (`asm` off, `libfuzzer-sys` only under `cfg(fuzzing)`) | Offline AV1 encoder for render-out and tools (ADR-3369). The Opus encoder reuses `unsafe-libopus`. |
| `cross-platform-determinism` (off): `regia_core` → `glam/scalar-math`, `glam/libm` | none (libm 0.2.16 is already in the tree and already glam's locked optional dependency) | MIT OR Apache-2.0 | None (glam's scalar path; pure-Rust libm) | glam without SSE2/NEON and with libm's `sinf`/`cosf`/`atan2f`… instead of the platform's, so crowd and pose math give the same bits on x86_64 and aarch64 and on every OS (ADR-5176). |

"Unsafe / native code" is the auditor's reading of each crate's documentation and known design, not a `cargo geiger`
count (geiger is not installed on the build host). The lead can run `cargo geiger --all-features -p regia_media` before
the pre-release security review.

New duplicate versions since v0.2.4 (all from the same new subtrees; `multiple-versions` stays `allow`):

| Crate | Versions | Why |
|---|---|---|
| digest, block-buffer, crypto-common, cpufeatures, chacha20 | one each since snow 0.10.3 | Resolved when `snow` moved to 0.10.3 and the RustCrypto 0.11/0.12 generation (ADR-13670). |
| zerocopy (and `-derive`) | 0.7.35 / 0.8.59 | `rav1d`; already a reviewed duplicate (§ 1 `rav1d` row). |
| accesskit_consumer | 0.35.0 / 0.36.0 / 0.38.0 | One per AccessKit platform adapter (upstream release set). |
| nom, rand, rand_core | 7.1.3 / 8.0.0; 0.9.5 / 0.10.x | `rav1e` 0.8 (`media-encode`, ADR-3369): nom 8 through av1-grain; rand 0.9 only under `cfg(fuzzing)`, never compiled. |

The full duplicate list (`cargo tree -d --workspace --all-features -e normal`, host target, at the
2026-11-10 lock) is 57 crate names; the older ones (glam
0.32 in the editor gizmo, rustix, getrandom, thiserror 1/2, syn 2/3, base64, and so on) predate v0.2.4 or follow
the coupling groups of § 2, which `cargo xtask check-versions` checks per runtime crate.

To repeat: `cargo deny check` and the strict recipe in § 4b; diff `git show v0.2.4:Cargo.lock` against the current lock.

**Delta since the 2026-11-01 audit (2026-11-06, deps-audit-v038).** `Cargo.lock` at `b7defd11a` (the security-deps-audit
commit) against this line; `cargo metadata` and `cargo deny check` (cargo-deny 0.20.2) on the build server. 913 → 923
`[[package]]` entries; the delta is two third-party changes plus first-party version moves:

| Change | Crate (locked) | Reached through | Audit |
|---|---|---|---|
| Added | socket2 0.6.5 (MIT OR Apache-2.0) | tokio `net` in `regia_cli` (`regia mcp --http`, § 1 row exists) | No build script, no proc macro, no vendored C; `unsafe` limited to socket options; no RustSec advisory; maintained |
| Bumped | async-executor 1.14.0 → 1.14.1 (MIT OR Apache-2.0) | bevy_tasks | 1.14.0 is yanked; the sbom change's lock-only fix (§ 4e); no build script; advisory-free |
| Version move | workspace crates 0.2.10 → 0.2.16; 8 new sample members | — | First-party; no new external crate enters the graph |

`cargo deny check` (all features, committed `deny.toml`, cargo-deny 0.20.2 on the build server, RustSec database of
2026-11-06): **advisories ok, bans ok, licenses ok, sources ok**; `deny.toml` is unchanged and no yanked crate
reported. The delta's additions carry no advisory (socket2, async-executor 1.14.1), and the strict view of § 4b
was clean on 2026-11-05 (§ 4e) with no advisory touching the 2026-11-06 delta. New duplicate versions created by
the delta: none. The duplicate ratchet (`docs/ci/duplicate-deps.txt`, ADR-3301) records the 53 standing
duplicates with
their removal paths (2026-11-10, fixrev-03-k: `--all-features` across the four shipping targets, so
platform-only and optional-feature duplicates are ratcheted too; the host-only all-features list is 57 names);
lock-only unification was attempted for each in this change and every attempt is refused by a
parent crate's semver cap, so none moved.

### 4e. Audit tooling: SBOM, asset licences, unused dependencies, duplicates (2026-11-05, ADR-2760)

What runs, when, and who reads it:

| Check | Command | When | Who reads it |
|---|---|---|---|
| Licences, advisories, bans, sources | `cargo deny check` (`deny.toml`, every feature on) | Merge gate; before each release tag; the advisory database is fetched fresh | Lead reads the gate log; any new advisory needs a fix or an ADR before it is ignored |
| Third-party notices and ported sources | `cargo xtask notices --check` (every feature, ADR-5556; offline while the resolve seal is fresh, ADR-5903) | `cargo xtask preflight`, merge gate | Lane that changed a dependency regenerates the file (`cargo xtask notices`, which also refreshes the seal) |
| Binary-asset licence record | `cargo xtask notices --check` (`docs/asset-licences.toml`); `--strict` also fails on `unknown` | Same; `--strict` before a release tag | Owner settles every `unknown` row (the report lists them) |
| Bill of materials | `cargo xtask sbom --profile engine\|game` (`game`: add the game's `--features crate/feature`, ADR-5903) | Per release; attach the `game` document to a game build | Owner and counsel (licence review), customers who ask for an SBOM |
| Unused dependencies | `cargo-machete --with-metadata` (installed outside the repository, not a project dependency), then confirm each hit | Before each release tag and after a large merge | Lead; a hit is a candidate, never an instruction (see below) |
| Duplicate versions | `cargo tree -d`, `cargo xtask check-versions` | Check-versions at the gate; the table below at each release | Lead; a duplicate inside a coupling group (§ 2) is a defect |
| New duplicate versions | `cargo xtask duplicate-deps` (`docs/ci/duplicate-deps.txt`) | `cargo xtask preflight`, merge gate | Lane that changed a dependency; a new duplicate fails until unified or recorded with a reason (ADR-3301) |

**Confirming an unused-dependency hit.** `cargo-machete` reads source text, so it misses macro-expanded paths, build
scripts behind a feature, and dependencies kept only to pin a feature. Read the crate, remove the line, then compile:
`cargo check --workspace --all-targets`, the Android check (`cargo ndk -t arm64-v8a check -p regia`), and the feature
matrix (`cargo xtask check-features`). What stays: `regia_editor` in the hot-reload and extension fixtures (a feature
anchor that keeps `regia_dylib` from relinking, specs/20 § 1), `android-activity` in `regia_platform` (the workspace
pins it with `game-activity`, which `winit` would otherwise resolve differently), `bindgen` and `cc` in `regia_dlss`
(build script, `sdk` feature), `profiling` in `lookdev` (optional, feature `profile-with-tracing`).

**Result of 2026-11-05.** `Cargo.lock` has 921 packages before and after: every removal was a dependency edge between
workspace crates or a crate that another crate still needs. Removed from crate `Cargo.toml` files: `regia_macros`
(regia), `regia_ecs` (regia_2d, regia_input, regia_script_lua, regia_xr, and the samples mm_locomotion and sim_bridge),
`blake3` and `crossbeam-channel` (regia_core), `regia_core` (regia_crash and ui_gallery; the `regia_fluid` edge was
also removed on this change's base but is restored at the merge — the coupling plugin reads `regia_core::math`,
`crates/regia_fluid/src/coupling.rs`), `uuid` (regia_ecs),
`anyhow` (regia_editor), `glam` (regia_ui), `thiserror` (regia_xr), `postcard` (anim_lab), `regia_scene` (boot_probe),
`regia_animation` (render_lab) and `png` (xtask); `proptest` left `[workspace.dependencies]` (no member used it).
`THIRD_PARTY_NOTICES.md` is regenerated by the lane's tooling; its only content delta is the `async-executor` row
moving 1.14.0 → 1.14.1 (the yanked-version lock-only fix below).

**Duplicates.** `cargo xtask check-versions` is green: bevy_ecs/reflect/tasks 0.20.0, glam 0.33.12, kira 0.12.5, naga
30.0.1, naga_oil 0.23.0, rapier3d 0.36.0, wgpu 30.0.1 and winit 0.30.13 resolve to one version in every runtime crate,
so there is no coupling-group defect. The other duplicate names in `Cargo.lock` (67 names; the `windows*`, `objc2*` and
`redox_syscall` families are platform-only and not listed). None is removable from this repository without a version
move of a dependency; ADR-2052 (3) and `cargo deny` propose no patch-level bump, so none was applied.

| Crate | Versions | Pulled by | Removable? |
|---|---|---|---|
| glam | 0.30, 0.31, 0.32 (also 0.33.12) | `nalgebra` conversion features via `glamx` (rapier3d, parry3d); 0.32 also `transform-gizmo` (editor, § 1) | Not a coupling defect: runtime trees resolve 0.33.12 only. Drops when nalgebra/glamx or the gizmo crate move |
| thiserror | 1.0.69 / 2.0.21 | 1.x: calloop, ndk, smithay-client-toolkit (winit stack) | With the winit/calloop move |
| syn | 2.0.119 / 3.0.6 | 2.x: bevy and older derive crates | With upstream releases |
| rustix, linux-raw-sys | 0.38.44 / 1.1.5 | 0.38: winit's calloop and smithay stack | With the winit move |
| calloop, calloop-wayland-source, smithay-client-toolkit, smol_str 0.2 | two each | winit 0.30.13 (old) against cosmic-text / smithay-clipboard (new) | Coupled to winit (AGENTS.md § 5); not touched |
| rustc-hash | 1.1.0 / 2.1.3 | 1.x: naga, naga_oil, wgpu-core | With the wgpu bump |
| codespan-reporting | 0.12.0 / 0.13.1 | naga_oil / naga | With naga_oil |
| base64 | 0.13.1 / 0.22.1 / 0.23.1 | gltf; regia_asset_pipeline, regia_cli, tiled, ureq; pem, rmcp | Pipeline-only (0.13); rest with upstream |
| minidump-common, scroll, scroll_derive, num-derive | two each | minidump-writer (0.26) against minidump 0.27 (cli-polish-crash moves the minidump crates) | Re-check after that change |
| quick-xml | 0.31.0 / 0.41.0 | tiled 0.16 (pipeline only, advisory ignores); wayland-scanner | Waits for a newer tiled (ADR-2052) |
| digest, block-buffer, crypto-common, cpufeatures, chacha20 | one each since snow 0.10.3 | `snow` 0.10.0 was on the RustCrypto 0.10 generation | Resolved: snow 0.10.3 (ADR-13670) |
| zerocopy | 0.7.35 / 0.8.59 | rav1d (media-codecs, off by default) | With rav1d 1.1.1 on crates.io |
| accesskit_consumer | 0.35 / 0.36 / 0.38 | one per platform adapter | Upstream release set |
| webpki-roots | 0.26.11 / 1.0.10 | ureq (shim over 1.x) in `regia_crash/tls` (cli, editor, and games with the `regia` feature `crash`, ADR-14452) | With ureq |
| itertools, hashbrown, heapless, getrandom, bitflags, libloading, skrifa, read-fonts, harfrust, font-types, miniz_oxide, downcast-rs, jni-sys, darling, spin, hash32, embedded-io | two or three | text stack (cosmic-text against epaint/egui), bevy, postcard, criterion (dev) | Each follows its parent crate |

**`cargo deny check`, 2026-11-05** (cargo-deny 0.20.2, run on the workstation through `the workstation-build.sh`):

- `cargo deny check` (all features, as `deny.toml` is committed): **advisories ok, bans ok, licenses ok, sources ok**, after one fix. The first run failed on one finding that is not an advisory text: `async-executor` 1.14.0 is **yanked** (`yanked = "deny"`; pulled in through `bevy_tasks`). `cargo update -p async-executor` moved it to 1.14.1 (patch level, `Cargo.lock` only, two lines).
- Default features (a copy of `deny.toml` with `all-features = false`): advisories ok, bans ok, licenses ok, sources ok. It prints "no crate matched" warnings for the ignores whose crates only the off-by-default features reach (`zvariant` and friends via `accesskit`), which is why the committed file keeps `all-features = true`.
- Strict view (§ 4b: dev-dependencies in, no ignores): exactly the seven already-ignored advisories (paste, ttf-parser, quick-xml 0.31 twice, zvariant, zbus_names, zvariant_derive) and nothing new. No new licence. `deny.toml` is unchanged.

How to repeat: `cargo deny check` (all features, from `deny.toml`); the default-feature view is the same file with
`all-features = false` in a copy; the strict view is § 4b. `cargo xtask sbom --profile game --out sbom-game.cdx.json`
writes the bill; `python3` with `jsonschema` validates it against CycloneDX's `bom-1.5.schema.json` (done once, 0 errors
on both profiles on 2026-11-05).

### 4f. MPL-2.0 dependencies (ADR-16920)

The MPL-2.0 is file-level copyleft: a changed MPL file stays under the MPL, and whoever ships it must offer that file's
source. An unmodified dependency from the registry meets this with a notice and a link to the upstream source. So a
third-party MPL crate is allowed on two conditions:

- **Unmodified.** The registry package at the locked version: no copy under `vendor/`, no `[patch]` or `[replace]` row,
  no fork. A fix goes upstream, or the crate is replaced.
- **Never copied.** No file, function or table of MPL source goes into this repository, and none is ported
  (`docs/01-cleanroom.md` § 2). The engine's own files carry an MPL-2.0 SPDX line, but that license is Regia's to give
  for Regia's code only: a copied file has another author, whose notice must stay on it, and the engine could not be
  offered under any other license later.

`cargo deny check licenses` reads crate manifests, so it cannot see either condition. `cargo xtask check-mpl` does
(preflight and CI): it fails on a file with the MPL's Exhibit A notice, on an MPL file whose header names a copyright
holder, on an MPL package under `vendor/`, on a patched MPL crate, and on an MPL crate in `THIRD_PARTY_NOTICES.md`
without a row here. It has no allowlist. It cannot see copied code whose header was removed; that stays a review rule.

Review of `deny.toml`: `MPL-2.0` stays on the general allow-list, not on a per-crate exception list, because every
engine crate declares it and is checked too (`[licenses.private] ignore = false`). The table is the per-crate list. The
rows come from crates.io (`[sources]` denies unknown registries and git sources), except boolmesh, which is the
unmodified upstream git revision named under "Hull-scale mesh boolean core" (ADR-15402). None is vendored or patched.

| Crate | Used by | For |
|---|---|---|
| symphonia | kira, `regia_audio` | Bounded decoding of compressed audio |
| symphonia-bundle-flac | symphonia | FLAC |
| symphonia-bundle-mp3 | symphonia | MP3 |
| symphonia-codec-pcm | symphonia | PCM |
| symphonia-codec-vorbis | symphonia | Vorbis |
| symphonia-common | symphonia | Shared tables of the symphonia crates |
| symphonia-core | symphonia | Its traits and buffers |
| symphonia-format-ogg | symphonia | Ogg container |
| symphonia-format-riff | symphonia | WAV container |
| symphonia-metadata | symphonia | Tag reading |
| audio_thread_priority | cpal, `regia_audio` (Windows) | Audio thread scheduling class |
| triple_buffer | kira | Lock-free hand-over between the game and audio threads |
| option-ext | dirs-sys, through dirs (`regia_platform`) | An `Option` helper of the user-folder lookup |
| boolmesh | `regia_mesh_bool` | Closed mesh booleans (ADR-15402) |

### 4a. Bundled default fonts (`crates/regia_ui/assets/fonts`)

The runtime UI embeds a default font set so unpinned text covers Latin, Arabic, CJK (incl. kana,
Hangul) and emoji on every platform — Android loads no system fonts at all (neither fontdb nor
cosmic-text has an Android loader), and desktop fallback only reaches installed super-families.
All OFL-1.1; licence texts ship next to the files; `subset.py` regenerates them (see its docstring
for the upstream sources and the derivation of each charset):

| Font | Family (fallback name) | Subset basis | Size |
|---|---|---|---|
| Inter Regular/Bold/Italic | Inter (sans-serif default) | full | 412/420/417 KiB |
| Noto Naskh Arabic | Noto Naskh Arabic | full Arabic block, joining GSUB kept | 142 KiB |
| Noto Sans SC | Noto Sans SC | Jun Da modern-Chinese top-2000 han (97.1 % of running text), full kana, CJK punctuation, fullwidth | 827 KiB |
| Noto Sans KR | Noto Sans KR | all 2350 KS X 1001:1998 Hangul syllables, compatibility jamo | 429 KiB |
| Noto Sans Hebrew | Noto Sans Hebrew | Hebrew block and presentation forms, layout tables kept (`subset_indic.py`, ADR-1842) | 16 KiB |
| Noto Sans Devanagari | Noto Sans Devanagari | Devanagari, extended and Vedic marks, GSUB/GPOS kept (`subset_indic.py`) | 162 KiB |
| Noto Sans Thai | Noto Sans Thai | Thai block, GSUB/GPOS kept (`subset_indic.py`) | 20 KiB |
| Noto Color Emoji | Noto Color Emoji | ~138 common UI emoji + regional indicators for common flags (CBDT bitmaps, GSUB ligatures) | 655 KiB |

Recorded in `THIRD_PARTY_NOTICES.md` (generated by `cargo xtask notices`). Not covered by
default (projects bundle their own): other Indic scripts, rare han,
uncommon emoji.

### 4b. Optional CJK and Indic script font pack (`font-packs/script-coverage`, ADR-15348)

Full regional CJK and Indic script coverage ships as an **optional font pack** outside the base
engine binary (never compiled with `include_bytes!`). Users install it on demand from the Regia
Editor (Localization panel -> Script Font Pack or `editor.script_fonts`), and `regia package`
pulls only the pack fonts (plus OFL notices) required by a project's shipping locales into
`assets/fonts/script-pack/`. Upstream OFL-1.1 releases are used directly with no third-party font
wrapper crate (`build_pack.py` documents the exact inputs):

| Font | Family (fallback name) | Upstream source & license | Scope | Size |
|---|---|---|---|---|
| `NotoSansCJKjp-Regular.otf` | Noto Sans CJK JP | `notofonts/noto-cjk` v2.004 (OFL-1.1) | JIS X 0208 Level 1 + full kana + Joyo supplement + CJK punctuation, full GSUB/GPOS | 1,678 KiB |
| `NotoSansCJKsc-Regular.otf` | Noto Sans CJK SC | `notofonts/noto-cjk` v2.004 (OFL-1.1) | GB2312 Level 1 + CJK punctuation + fullwidth, full GSUB/GPOS | 1,532 KiB |
| `NotoSansCJKtc-Regular.otf` | Noto Sans CJK TC | `notofonts/noto-cjk` v2.004 (OFL-1.1) | Big5 Level 1 + Bopomofo + CJK punctuation + fullwidth, full GSUB/GPOS | 2,909 KiB |
| `NotoSansCJKkr-Regular.otf` | Noto Sans CJK KR | `notofonts/noto-cjk` v2.004 (OFL-1.1) | KS X 1001 Hangul + Jamo + common Hanja + CJK punctuation, full GSUB/GPOS | 948 KiB |
| `NotoSansDevanagari-Regular.ttf` | Noto Sans Devanagari | `notofonts/noto-fonts` v2.001 (OFL-1.1) | Unmodified full Devanagari face with conjunct GSUB/GPOS | 223 KiB |
| `NotoSansBengali-Regular.ttf` | Noto Sans Bengali | `notofonts/noto-fonts` v2.001 (OFL-1.1) | Unmodified full Bengali face with conjunct GSUB/GPOS | 197 KiB |
| `NotoSansTamil-Regular.ttf` | Noto Sans Tamil | `notofonts/noto-fonts` v2.001 (OFL-1.1) | Unmodified full Tamil face with conjunct/ligature GSUB/GPOS | 70 KiB |
| `NotoSansTelugu-Regular.ttf` | Noto Sans Telugu | `notofonts/noto-fonts` v2.001 (OFL-1.1) | Unmodified full Telugu face with conjunct GSUB/GPOS | 190 KiB |
| `NotoSansKannada-Regular.ttf` | Noto Sans Kannada | `notofonts/noto-fonts` v2.001 (OFL-1.1) | Unmodified full Kannada face with conjunct GSUB/GPOS | 148 KiB |
| `NotoSansMalayalam-Regular.ttf` | Noto Sans Malayalam | `notofonts/noto-fonts` v2.001 (OFL-1.1) | Unmodified full Malayalam face with conjunct GSUB/GPOS | 107 KiB |
| `NotoSansGujarati-Regular.ttf` | Noto Sans Gujarati | `notofonts/noto-fonts` v2.001 (OFL-1.1) | Unmodified full Gujarati face with conjunct GSUB/GPOS | 200 KiB |
| `NotoSansGurmukhi-Regular.ttf` | Noto Sans Gurmukhi | `notofonts/noto-fonts` v2.001 (OFL-1.1) | Unmodified full Gurmukhi face with conjunct GSUB/GPOS | 51 KiB |

OFL-1.1 license texts (`LICENSE-OFL-1.1.txt`, `LICENSE-NotoSansCJK.txt`, `LICENSE-NotoSansIndic.txt`)
and `NOTICES.md` ship alongside the pack and are copied into exports whenever any pack font is staged.
Recorded in `docs/asset-licences.toml` and `THIRD_PARTY_NOTICES.md`.

### 4c. Ported source without a new dependency (ADR-086)

Source ported into a crate (not linked as a crate) is listed in `docs/ported-sources.toml`, carries the upstream notice
in each file's header and is rendered into `THIRD_PARTY_NOTICES.md` by `cargo xtask notices`. Lightmap UV atlas:

| Upstream | Licence | Ported into | ADR |
|---|---|---|---|
| xatlas (jpcy/xatlas `f700c77`; includes thekla_atlas / NVIDIA Texture Tools and Fast-BVH notices) | MIT | `regia_asset_pipeline::atlas` (pipeline only) | ADR-1483 |
| A partner game, the owner's own game (`[[partner]]` rows: crate, path, lines, commit, mark, class; no notice rendered) | the owner's own code (copy exception, owner 2026-11-16) | planned: `regia_detsim`, `regia_world_geom`, `regia_nav::det`, `regia_net` lockstep, `regia_framework::rules` | ADR-8012 |
| foil (codepawl/foil `3a52578`; `crates/` only) | MIT | `regia_asset_pipeline::atlas::foil` (pipeline only) | ADR-16899 |

## 5. Features

Umbrella `regia` crate features (all default-on except where noted):
`physics`, `audio`, `animation`, `ui`, `framework`, `terrain` (from M13), `vfx` (from M14),
`hot-reload` (off; editor/dev only), `tracy` (off), `dev-assets` (on in debug; reads the cooked cache +
watches files), `agent` (on in dev builds and the editor; off under `shipping` unless the game opts in —
`specs/23` § 2), `steam` (off; `specs/24`; the stub without the Steamworks client), `steamworks` (off; `steam` plus `regia_steam/steamworks`, ADR-14452), `crash` (off; opt-in crash + match-log upload, `specs/21` § 5,
re-exporting `regia_crash` as `regia::crash` with its `tls` transport for `https://`, ADR-14452),
`shipping` (off; strips debug UI, dev console, file watching,
asserts that are not invariants), `media` (off; video playback as `regia::media`, ADR-1670) and
`media-codecs` (off; adds the AV1, Opus and Vorbis decoders, `regia_media/video`, ADR-1869) and
`media-codecs-asm` (off; adds the x86 AV1 assembly, needs `nasm` on PATH, ADR-1869 § 2),
`voice-opus` (off; Opus for voice chat through `regia::media`, ADR-1911),
`voice-denoise-rnn` (off; the recurrent network behind voice chat's `strong` noise suppression, ADR-16837),
`voice-net` (off; voice chat over the net runtime, `regia_net/voice`, ADR-1911) and
`accesskit` (off; the screen-reader OS bridge through AccessKit, needs `ui`, ADR-1998).
`media-encode` (off; the offline AV1/Opus WebM encoder for render-out and tools, `regia_media/media-encode` and
`regia_agent/media-encode`, ADR-3369; never in a shipped game; `regia_cli` turns it on by default).

`regia_internal` is the umbrella (ADR-15801). The public `regia` crate is a facade: `link-static`
(default, also implied by `client` and `server`) re-exports `regia_internal`, and `hot-reload`
(off by default) re-exports `regia_dylib` and does not also link the static umbrella.
`regia_dylib` forwards each feature as `regia_internal/<feature>`. The facade forwards each
feature as `regia_internal?/<feature>` and `regia_dylib?/<feature>`.

## 6. Build speed (iteration is a feature)

Rust compile times are the most common complaint about Rust game development. Budgets, measured on
the desktop reference machine and reported by CI (`cargo build --timings` artifacts):

| Build | Budget |
|---|---|
| Incremental rebuild of a game crate after a one-line change (dev profile) | ≤ 5 s |
| Hot reload visible in the running editor after save | ≤ 10 s |
| Clean build of the editor (dev) | ≤ 6 min |
| Clean shipping build of a sample | ≤ 15 min |

Settings (M0):
- `[profile.dev] debug = "line-tables-only"` for workspace crates; dependencies at `opt-level = 3` (set).
- Linkers: `rust-lld` (the default on x86_64 Linux since Rust 1.90 in rustup toolchains) or `mold`/`wild` via
  `.cargo/config.toml` when installed; `lld-link` on Windows; Apple's default linker on macOS.
- `split-debuginfo = "unpacked"` on Linux/macOS dev builds.
- Optional: Cranelift codegen backend for game crates in dev where the toolchain provides it; `sccache`
  for CI and clean builds.
- Keep the game crate small and the engine prebuilt: the editor and engine are compiled once; only the
  game crate recompiles during iteration (`specs/20`).
- Any change that regresses a budget by more than 20% needs an ADR.

## 7. Dependencies added by the revised plan (not in the skeleton until their milestone)

| Crate | Milestone | Notes |
|---|---|---|
| rmcp =3.12.0 (Apache-2.0) | M2 | Official Rust MCP SDK, for `regia mcp`; security update in ADR-4855; `default-features = false` drops optional `chrono` (ADR-16623) |
| serde_json | M2 | Agent protocol (JSON-RPC 2.0); `regia_render` sizes the GPU breadcrumb report against its 64 KiB cap (spec 54). Feature `float_roundtrip` (ADR-1917): numbers parse correctly rounded, so a float an agent sends arrives exactly and re-encodes to the same text |
| png 0.18 | M2 | PNG encoding for agent `screenshot` in runtime dev builds (`image` stays pipeline- and test-only, `06` § 7) |
| tokio-tungstenite or tungstenite | M2 | Agent protocol WebSocket transport (pick in M2; ADR) |
| subsecond | M2 spike | Evaluated (bevy_ecs feature `hotpatching`). Not adopted and not a workspace dependency (ADR-015). |
| steamworks 0.13 (MIT/Apache) + Steamworks SDK (Valve agreement) | M19 | `deny.toml` exception, ADR |
| cpal input streams (already via kira's cpal) | M8 | Voice capture |
| ureq 2.12 (MIT OR Apache-2.0) + rustls 0.23 (`ring`, Apache-2.0/ISC/MIT) + webpki-roots 0.26 (CDLA-Permissive-2.0 since 0.26.11; MPL-2.0 before) | crash-upload (a partner game alpha blocker, specs/21 § 5) | **Approved (lead decision, ADR-033).** HTTPS POST for the opt-in `regia_crash` uploader, behind its off-by-default `tls` feature. `ureq` `default-features = false, features = ["tls"]` uses rustls with the `ring` provider — no native-tls/openssl, no cmake/C build, cross-compiles to Android. `http://` still uses the dependency-free `std::net` transport (for local dev servers and the offline tests). `cargo deny` checks it in the gate since ADR-1378 (`all-features = true`); before that the feature was outside the checked graph, and the 2026-10-22 audit found six rustls/webpki advisories and the CDLA-Permissive-2.0 licence there (§ 4b) |
| oidn 2.5.1 (MIT) + Intel Open Image Denoise 2.5.1 native library (Apache-2.0, not vendored) | oidn-preview (oss-survey3 item 10) | **Tools only.** Optional dependency of `regia_pt` behind its off-by-default `denoise` feature (re-exposed as `regia_agent/denoise`, which implies `reference-trace`): OIDN previews of low-spp reference traces (`seeing.reference_trace(denoise: true)`, `pt_denoise`). Never a runtime crate's dependency, never on Android. Default `pkg-config` feature only — the crate's `bundled` feature (downloads a release in `build.rs`) is not used. Build: `OIDN_DIR` (or pkg-config) points at an OIDN 2.5+ install; run: `LD_LIBRARY_PATH=$OIDN_DIR/lib`. Farm: `<build-dir>` (the official `oidn-2.5.1.x86_64.linux.tar.gz`, sha256 `743c3e2a…37cd6`, matching oidn-rs's pinned hash). `cargo deny` checks it in the gate (`all-features = true`, ADR-1378; MIT, on the § 4 allow-list) |
| ufbx 0.11.5 (MIT OR Unlicense; bundles the ufbx 0.23.1 C parser, Copyright (c) 2020 Samuli Raivio, same licence) | fbx-import (v0.1.28, ADR-1602) | **Pipeline only.** Dependency of `regia_asset_pipeline` (cook, CLI, editor) for FBX import; never a runtime crate's dependency (`xtask/src/layers.rs` `RUNTIME_FORBIDDEN_EXACT`), never in a shipped game, never on Android. Pinned `=0.11.5`; its `build.rs` compiles `ufbx.c` with `cc` (no system library, no download). Used under the MIT alternative (on the § 4 allow-list; Unlicense is the other). The crate package does not include the LICENSE file; the text was confirmed from github.com/ufbx/ufbx and github.com/ufbx/ufbx-rust on 2026-10-28. Untrusted-input caps and the Rust pre-scan run before the C parser (ADR-1602, `book/agents/fbx-import.md`) |
| i_overlay 9.1 (MIT OR Apache-2.0; with its i_float, i_shape, i_tree and i_key_sort helper crates by the same author, MIT; i_float pulls the already-locked pure-Rust `libm`, used by its float adapter, not by the integer API Regia calls) | spec 64 polygons (sprint b18, ADR-1664) | Runtime dependency of `regia_procgen` only: polygon union, intersection, difference and xor on the 1 mm integer grid (`regia_procgen::polygon`, i64 engine). Pure Rust, no `build.rs`, no system library; no cargo feature gate because `Anchored` runtime generation uses it. `allow_multithreading` stays off (rayon not pulled; results single-threaded and deterministic). Fallback named by the spec if it ever has to go: a Martinez-Rueda sweep on the same grid behind the same module API |
| rav1d 1.1.1 (BSD-2-Clause; git rev `2e7216c2`, until 1.1.1 is on crates.io) | media-codecs (ADR-1593, ADR-1869) | **Runtime, optional.** AV1 decoding in `regia_media` behind its `av1` feature (part of `video`; `regia/media-codecs`, off by default). The Rust port of dav1d by the Prossimo project (memorysafety/rav1d), used through its safe Rust API (`Decoder`, `Picture`) by `regia_media::av1`, the only module that calls it; 1.1.0 from crates.io panicked across its C ABI on a fuzzed stream (ADR-1869 § 1). `deny.toml` allows this one git source. `default-features = false` with `bitdepth_8` and `bitdepth_16`; on aarch64 also `asm`, `asm_arm64_dotprod`, `asm_arm64_i8mm`, `asm_arm64_sve2` (GNU `.S` files assembled by `cc` with the target clang). x86 assembly is off: it needs NASM, which ADR-1593 § 5 keeps out of the build. Pulls `av-data` (MIT, the color enums of the API), `atomig`, `static_assertions`, `to_method` (CC0-1.0), `assert_matches`, `zerocopy 0.7` (a reviewed duplicate in `deny.toml`) and the build-only `nasm-rs` (never invoked without x86 `asm`). Builds with cargo alone for Linux, Windows MSVC (`cargo xwin`), Android aarch64 and macOS |
| unsafe-libopus =0.2.0 (BSD-3-Clause) | media-codecs, voice-real (ADR-1593, ADR-1869, ADR-1911) | **Runtime, optional.** libopus 1.3.1 (Xiph.Org, BSD-3-Clause) translated to unsafe Rust with c2rust, no C toolchain and no cmake (the published libopus `-sys` crates all build with cmake, which spec 59 § 3 rejects). In `regia_media`: Opus decoding of media tracks behind `opus` (wrapped by `regia_media::opus`) and voice chat, encoder and decoder, behind `voice-opus` (`regia/voice-opus`, off by default; wrapped by `regia_media::voice_opus`, which reaches `regia_audio::voice_chat` through `VoiceCodecProvider`, so `regia_audio` links no codec). Pulls `arrayref` (BSD-2-Clause) and `num-complex` (MIT OR Apache-2.0) |
| lewton 0.10.2 (MIT OR Apache-2.0) | media-codecs (specs/50 § 9, ADR-1869) | **Runtime, optional.** Vendored and patched at `vendor/lewton` (ADR-2164). Vorbis decoding of media tracks in `regia_media` behind its `vorbis` feature; safe Rust, `default-features = false` (no Ogg layer: WebM blocks carry raw Vorbis packets). Pulls `tinyvec` and `byteorder` (both already in the tree). `symphonia` stays out of `regia_media` |
| nnnoiseless 0.5.2 (BSD-3-Clause; copyright Joe Neeman 2020, Mozilla 2017, Jean-Marc Valin 2007-2017, Xiph.Org Foundation 2005-2017, Mark Borgerding 2003-2004) | voice chat strong noise suppression (ADR-16837, specs/59 § 2.7) | **Runtime, optional.** RNNoise in Rust, with its trained weights (`src/weights.rnn`, 87,521 bytes) in the same package under the same `COPYING`. In `regia_audio::voice_chat` behind `voice-denoise-rnn` (`regia/voice-denoise-rnn`, off by default). `default-features = false`: the defaults add the crate's command-line tool. Pulls `easyfft`, `realfft`, `generic_singleton`, `anymap3` and `array-init` (§ 1 audit table) |
| vorbis_rs 0.5.6 (BSD-3-Clause) + aotuv_lancer_vorbis_sys 0.1.6 + ogg_next_sys 0.1.5 (BSD-3-Clause; bundle the Xiph libvorbis/libogg C sources with the aoTuV and Lancer patches, Copyright (c) Xiph.Org Foundation and contributors, same licence) | audio-cook-transcode (v0.1.28, ADR-3230, ADR-1593) | **Pipeline only.** Dependency of `regia_asset_pipeline` (cook, package) for the Ogg Vorbis encoder; never a runtime crate's dependency (`xtask/src/layers.rs` `RUNTIME_FORBIDDEN_EXACT`), never in a shipped game, never on Android (the cook runs on the desktop host). `default-features = false`: no random stream serial, so the output is byte-reproducible. The `build.rs` of the `-sys` crates compiles the bundled C with `cc` (no system library, no download). The crates' LICENSE texts were confirmed from github.com/ComunidadAylas/vorbis-rs on 2026-11-06 |
| mlua 0.12.2 (MIT) + mlua-sys 0.13 (MIT) + lua-src 551.x (MIT; bundles the PUC-Rio Lua 5.1.5 C sources, Copyright (C) 1994-2012 Lua.org, PUC-Rio, MIT) + bstr 1 (MIT OR Apache-2.0, new in the tree) | lua-mods (v0.1.28 sprint e5, ADR-1751) | **Optional runtime crate.** Dependency of `regia_script_lua` only (plus the dev-only `regia_perf_contract` bench, ADR-16260), reached through the facade's off-by-default `lua` feature; the agent server and every other runtime crate stay free of it. Pinned `=0.12.2`, features `lua51`, `vendored` (lua-src compiles Lua 5.1.5 with `cc`: no system Lua, no pkg-config, no download), `send` (a state is a Send + Sync resource). Builds with the platform C compiler on Linux, Windows (MSVC, `cargo xwin` clang-cl) and Android aarch64 (NDK clang). Its other dependencies (either, num-traits, parking_lot, rustc-hash 2, libc, cc, cfg-if, pkg-config) are already locked. `Cargo.lock` also lists mlua-sys's optional `luajit-src` 210.x (MIT) and `which` 8 (MIT), never compiled with these features (cargo locks optional dependencies of every feature). The Lua licence text ships as `regia_script_lua::LUA_LICENSE_NOTICE` because the notices generator lists crates, not the C sources inside lua-src. |
| accesskit 0.24.1 + accesskit_unix 0.21.1 + accesskit_windows 0.32.1 + accesskit_macos 0.26.3 (all MIT OR Apache-2.0); accesskit_consumer 0.36 (MIT OR Apache-2.0, `regia_ui` dev-dependency) | screen-reader OS bridge (gap audit D12, ADR-1998; the owner moved AccessKit off the Parked list on 2026-10-31) | **Runtime, optional.** `regia_platform` and `regia_ui` feature `accesskit`, `regia` feature `accesskit` (forwarded by `regia_dylib`), off by default. `accesskit` is the version egui 0.36 already locks; the adapters are target-gated: `accesskit_unix` on Linux (`default-features = false`, `async-io`; AT-SPI over `zbus` 5 with `atspi` 0.29, `async-io`, `async-executor` and their helpers, all MIT or MIT OR Apache-2.0, new in the tree), `accesskit_windows` on Windows (`windows` 0.62, already locked), `accesskit_macos` on macOS (`objc2` 0.5, already locked). No Android adapter. `accesskit_consumer` comes in three versions (0.35 via the Windows adapter, 0.36 via the Unix one and the tests, 0.38 via the macOS one; the upstream release set); `multiple-versions` is `allow`. Coupled to egui: bump with the GPU/UI group (§ 2). |
| regex 1 (MIT OR Apache-2.0) | sprint perf-budget-harness (ADR-2704) | **Dev tool only**, dependency of `xtask`: `cargo xtask perf-budgets` matches the metric regex of each `docs/perf/budgets.ron` entry. Already in the lock file through criterion and tracing-subscriber, so no new crate enters the tree. |
| rav1e =0.8.1 (BSD-2-Clause) | video-encode-av1 (ADR-1593, ADR-3369) | **Tools, optional.** AV1 encoding in `regia_media::encode::av1` behind `media-encode` (off by default; `regia/media-encode`, `regia_agent/media-encode`, on by default in `regia_cli` for `regia media encode`). Pure Rust from Xiph/Mozilla, used through its safe API. `default-features = false` plus `threading` (rayon through `maybe-rayon`); `asm` stays off because rav1e's x86 kernels need NASM (ADR-1593 § 5). Chosen over libaom and SVT-AV1 (better and faster respectively, but cmake + NASM C builds) with the measurements in ADR-3369. Encoding is for render-out and tools only, never a shipped game's runtime path (ADR-1593 § 1) |
| objc2 0.6.4 (MIT), feature `disable-encoding-assertions` | mac-pass-v0216 (ADR-3373) | **Tests only, macOS only.** A `[target.'cfg(target_os = "macos")'.dev-dependencies]` entry of `regia_render` that turns off objc2's debug-build check of every Objective-C message encoding: the check allocated on each Metal call (about 1500 of a steady frame's 1873 heap allocations on the M5), so the allocation-count tests measured objc2 there, not the renderer. objc2 0.6.4 is already locked through wgpu-hal; no new crate. Release builds never run the check, and builds without tests do not activate dev-dependencies. |
| accesskit_android 0.7.5 (MIT OR Apache-2.0) | TalkBack bridge (ADR-3454, amends ADR-1998 § 6) | **Runtime, optional, Android only.** `regia_platform` feature `accesskit` (already off by default; `regia` and `regia_dylib` already forward it). `default-features = false`, feature `embedded-dex` (the Java class `dev.accesskit.android.Delegate` loads from a dex file inside the crate, so the activity shim is unchanged). Depends on `accesskit` ^0.24.1 (the locked 0.24.1) and `accesskit_consumer` ^0.38.0 (already in the lock). Also pulls `jni` 0.21.1 beside the workspace `jni` 0.22; call sites use `accesskit_android::jni` and do not mix the two. 0.8.0 and 0.9.0 need `accesskit` 0.25 and were not taken. `multiple-versions` stays `allow`; the new duplicate is listed in `deny.toml`. |
| openusd =0.9.0 (MIT; mxpv/openusd, release `7066831e1b630a30a0dd45859cc93df8810102f0`) with `logos` 0.16.1 (MIT OR Apache-2.0), `zip` 9.9.0 (MIT; `deflate` feature, replacing zip 8; `zopfli` 0.8.4, Apache-2.0, stays as zip's deflate encoder), `strum` and `strum_macros` 0.28.0 (MIT, a second version beside 0.27, `deny.toml` skip entry), `rustc-hash` 2.1.3 and `windows-sys` 0.61.2 (MIT OR Apache-2.0, already locked; the published crate does not pull `windows-sys` 0.101). Direct dependencies also include `bitflags` 2.13.2, `bytemuck`, `derive_more`, `half`, `lz4_flex`, `num-traits`, `regex-lite`, `thiserror` 2.0.21 and `zmij` 1.0.23 (MIT, already locked through `serde_json`). The lock update moves `typed-path` 0.12.4 to 0.13.0 (MIT OR Apache-2.0; not an openusd direct dependency) and adds `constant_time_eq` 0.6.2 beside 0.4.2 and `zeroize_derive` 1.5.0. `percent-encoding` 2.3.2 stays from other crates; openusd 0.9 does not depend on it. Typed schemas live in the separate `openusd-schemas` crate and are not a dependency. `openusd-mtlx` 0.9.0 is not published, so it is not a dependency | import-usd (T2.14, ADR-3235, ADR-15569) | **Pipeline only.** Dependency of `regia_asset_pipeline` (cook, CLI, editor) for USD import and USDC export: pure-Rust reader and crate writer of `.usda`, `.usdc` and `.usdz` with stage composition. Never a runtime crate's dependency, never on Android. `default-features = false` (no `mmap`, no `serde`, no `rayon`). The importer reads every file itself (caps, project confinement, cycle and depth checks) and composes through a resolver that serves only those bytes; `.usdz` entries must be stored uncompressed (the reader refuses compressed entries), so the `zip` deflate code is linked but not used on package entries. `export_usdc` writes a binary crate (meshes, translate samples, UsdPreviewSurface, a translation-only skeleton, skin weights). A `standard_surface` shader is mapped by the existing MaterialX importer. Fuzzed by `import.usd` and `import.usdz`. |
| objc2-metal 0.3.2 (Zlib OR Apache-2.0 OR MIT), `default-features = false`, features `std`, `MTLDevice` | mac-pass-v048 (ADR-5860); iOS since v08-ios-perf (ADR-10913) | **Runtime, macOS and iOS.** A `[target.'cfg(any(target_os = "macos", target_os = "ios"))'.dependencies]` entry of `regia_render`: `platform/macos.rs` and `platform/ios.rs` read `MTLDevice.currentAllocatedSize` through `wgpu::Device::as_hal::<Metal>` for `MemoryReport::device_allocated_bytes`, so a GPU memory cap is measured on Metal too (Metal has no allocator report). Already locked through wgpu-hal 30's Metal backend, same version, and both features are a subset of the ones wgpu-hal enables, so no new crate or build. Coupled to wgpu: bump with the GPU/UI group (§ 2). |
| objc2-metal-fx 0.3.2 (Zlib OR Apache-2.0 OR MIT), `default-features = false`, features `std`, `MTLFXSpatialScaler`, `MTLFXTemporalScaler`; objc2 0.6.4 (MIT) | macos-metalfx (ADR-16909) | **Runtime, optional, macOS only.** `[target.'cfg(target_os = "macos")'.dependencies]` entries of `regia_render`, both optional behind its feature `metalfx` (off by default, forwarded by `regia` and `regia_dylib`): `upscaler/vendor/metalfx/native.rs` calls Apple's MetalFX scalers on the Metal device wgpu renders with. The crate holds generated declarations only; the framework itself is part of macOS, so nothing is bundled. New to the lock: `objc2-metal-fx`. Its own dependencies (objc2, objc2-foundation, objc2-metal) are locked through wgpu-hal at the same versions. Coupled to wgpu: bump with the GPU/UI group (§ 2). |
| objc2 0.6.4 (MIT), objc2-foundation 0.3.2 and objc2-app-kit 0.3.2 (Zlib OR Apache-2.0 OR MIT), `default-features = false`; features `std`, `NSString`; `std`, `NSApplication`, `NSResponder`, `NSMenu`, `NSMenuItem`, `NSEvent` | macos-editor-polish (ADR-10152) | **Editor, macOS only.** A `[target.'cfg(target_os = "macos")'.dependencies]` entry of `regia_editor`: `os_input_macos.rs` builds the native menu bar (NSMenu, NSMenuItem, one action-target class) from the editor's menu model, replacing winit's default menu. All three are already locked through `rfd` 0.17 and `arboard` at these versions; no new crate. Coupled to winit/egui through those crates: bump with the GPU/UI group (§ 2). |
| luau0-src 0.22.0+luau740 (MIT; vendors Luau C++, Copyright (c) 2022-2025 Aleksandr Orlenko (luau-src crate), Copyright (c) 2019-2024 Roblox Corporation and Copyright (c) 1994–2019 Lua.org, PUC-Rio, MIT) | lua dialect (ADR-15578, amends the mlua row above) | **Optional runtime, not a new direct crate.** The workspace `mlua` pin is now `default-features = false`. `regia_script_lua` enables `vendored` and `send` plus exactly one of `mlua/lua51` (default) or `mlua/luau`. `luau` compiles Luau through `luau0-src` (`cc`, no download, no system library). Native code generation stays off (`luau-jit` and `luau-codegen` are not enabled). `regia` feature `luau` and `regia_dylib` feature `luau` select it; `lua` stays Lua 5.1. The two dialects do not build together. The notice text is `regia_script_lua::LUAU_LICENSE_NOTICE`. |
| objc2 0.6.4 (MIT), objc2-foundation 0.3.2 and objc2-app-kit 0.3.2 (Zlib OR Apache-2.0 OR MIT), block2 0.6.2 (MIT), `default-features = false` for the two framework crates; features `std`, `NSString`, `NSNotification`, `NSOperation`, `block2`; `std`, `NSAccessibility`, `NSWorkspace` | v097-os-accessibility-follow (ADR-16831) | **Runtime, macOS only.** Optional `[target.'cfg(target_os = "macos")'.dependencies]` entries of `regia_platform`, turned on by its `window` feature: `platform/macos/accessibility_watch.rs` reads the `NSWorkspace` accessibility display options (increase contrast, reduce motion) and observes their change notification with a block. All four crates and versions are already in the tree (`regia_editor`, winit, wgpu). Linux and Windows add no crate: Linux runs the desktop's `gdbus`, Windows uses the `Win32_UI_Accessibility` feature of the windows-sys already in use. |

## 8. Licence of Regia Engine itself
Regia Engine is under the Mozilla Public License 2.0 (`LICENSE`, `docs/07-licensing.md`, ADR-10225). The
workspace declares `license = "MPL-2.0"` and every engine crate inherits it (`license.workspace = true`); sample
and template crates declare `license = "MIT-0"`; all keep `publish = false`. `cargo deny check licenses` checks
the workspace's own crates too (`[licenses.private] ignore = false`).

Dependency licence policy: a dependency must be under a licence on the allow-list in § 4 (permissive licences,
MPL-2.0 and the listed font/data licences). Those are all compatible with shipping Regia under the MPL and with a
game shipping closed: **no GPL, LGPL or AGPL** code is linked (an LGPL-only crate, for example, would force a game
to allow relinking), and no licence that adds conditions on the game's own files. A new licence needs an ADR and a
`deny.toml` change. Third-party notices ship with every build; `regia package` also writes the engine's own MPL
notice with the source location (`REGIA-ENGINE-NOTICE.txt`). Every first-party `.rs`/`.wgsl` file starts with its
SPDX line (`cargo xtask spdx --check`); ported files carry their upstream licence's id.

Integration kbatch2 (2026-11-09): rmcp and rmcp-macros select 3.9.0 to resolve
RUSTSEC-2026-0457, RUSTSEC-2026-0461 and RUSTSEC-2026-0462 reported by `cargo deny check`.
The SDK adds transitive `sha2 0.11.1` (MIT OR Apache-2.0), used only by the CLI SDK;
the pre-existing sha2 version used elsewhere is unchanged. No runtime dependency is added.

### Server-bot dependency direction (ADR-3346)

`regia_ai/net` adds only the existing workspace `regia_net` crate and enables `regia_framework/net`; it adds
no external package or licence. The optional dependency keeps behaviour-tree bot scheduling in `regia_ai`,
which already depends on the framework, and avoids a framework → AI dependency cycle. `regia/server`
forwards the feature.

**v0.2.23 integration (ADR-4949).** Restoring spawn-order extraction in `regia_2d`
restores its direct `regia_ecs` workspace dependency, removed by the 2026-11-05
unused-dependency audit. No external package or license is added.


### XeSS Super Resolution (ADR-4656, optional Windows runtime)

`regia_xess` sits at platform layer 0b. `regia_render/xess`, `regia/xess` and
`regia_dylib/xess` enable its `sdk` build feature. It reuses workspace `wgpu` 30,
`ash` 0.38 (MIT OR Apache-2.0), `libloading` 0.9 (ISC), `bindgen` 0.73
(BSD-3-Clause; build time only), `thiserror` and `tracing` (MIT OR Apache-2.0 / MIT).
The direct runtime `libloading` exception is limited to this vendor DLL boundary.

Intel XeSS SDK bundle **3.0.2**, [official release](https://github.com/intel/xess/releases/tag/v3.0.2),
is external, owner-approved 2026-10-12 and download-approved 2026-11-08.
`XESS_SDK` names its absolute root; `VULKAN_SDK` names a Vulkan headers installation.
Bindgen writes declarations only to Cargo OUT_DIR. No SDK files or generated bindings are
committed. Without the SDK, Linux, Windows and Android build the `not_linked` stub.
The runtime uses Intel Simplified Software License (Version October 2022); its
SR DLL version is distinct from the bundle version (bundle 3.0.2 carries 2.0.2.68).
A XeSS-enabled distribution must include the unmodified `bin/libxess.dll`, the SDK's
`LICENSE.txt` and `third-party-programs.txt`, preserving all required notices.
Frame generation and low-latency DLLs are not used by this SR adapter. Place the runtime
beside the executable or in an absolute directory named by `REGIA_XESS_PATH`.

Pristine SDK archive SHA-256: `88b8a373f30e33f3558a77a93e634f11b8132fc3047ea1a8edeead32b8471990`.

### Notices scope: every optional feature (ADR-5556)

`cargo xtask notices` resolves each shipped crate with `--all-features`, the same graph `deny.toml` checks
(`all-features = true`). `regia package` copies `THIRD_PARTY_NOTICES.md` into every game's package (ADR-1379), so a
crate that only an off-by-default feature links (`regia/accesskit`, `regia/net-quic`, `regia/physics2d`,
`regia/static-dxc`, `regia_steam/steamworks`, `regia_pt/denoise`, ...) is listed as well. A change that adds an optional
dependency therefore regenerates the notices too. The demo's own list (`cargo xtask demo-notices`, ADR-4847) stays
exactly the demo binary's normal tree. Vendor runtimes that a crate bundles rather than builds (Valve's `steam_api`
inside `steamworks-sys`) are an open owner/counsel item in ADR-5556.

### `regia_gen`: procedural mesh helpers (ADR-7240)

`crates/regia_gen` is a workspace crate at layer 2 (systems; `xtask/src/layers.rs`): extrude with bevel,
lathe, boolean-lite plane clipping and convex intersection, planar and box UV projection, and recipe
building over `regia_asset::CpuMesh` (spec 23 § 6). It depends on `regia_core` (the deterministic
`math::det::sin_cos`), `regia_asset`, and the existing workspace crates `serde`, `thiserror`, `blake3`
and `tracing`; `serde_json` is a dev-dependency. No new external dependency, so nothing changes in
`deny.toml` or the notices. `regia_agent` depends on it for `gen.mesh`. It is not in the API-snapshot
`STABLE_CRATES` list yet (new, unstable surface). ADR-7280 adds the texture and heightfield half (noise,
masks, mesh edge/cavity and wear masks, `Heightfield` tools, `gen.texture` and `gen.heightfield`) with no
new dependency; it also uses `regia_core::math::det::{cos, det_powf}`.
ADR-8515 adds the terrain carving and analysis operators (`regia_gen::terrain_ops`); `regia_procgen` (layer 3)
now depends on `regia_gen` for its `terrain.carve_*`, `terrain.grooves`, `terrain.open_pit` and `terrain.slope_mask`
nodes. No new external dependency.

### `regia_detsim` and `regia_world_geom`: crates a partner game's sim links (ADR-8012, planned)

Two new workspace crates, created by their build changes (F-01 and W-01 of the partner-absorb plan), recorded here ahead
of them (ADR-8012 A-5):

| Crate | Layer | Depends on | New external dependency | Notes |
|---|---|---|---|---|
| `regia_detsim` | 0a (Foundation, beside `regia_core`; no ECS, GPU or platform crate) | `regia_phys_core`, `libm` (`serde`/`tracing` when a module needs them), `bevy_tasks` (`par`, ADR-16119) | `libm = "=0.2.16"` direct, exact pin (MIT OR Apache-2.0; already in the tree via glam and i_float, so the lockfile does not change) | `math` (transcendentals with a partner game's exact bits), tick constants, the desync hash, deterministic ids and broadphase, the hover step; the `cargo xtask det-scan` lockstep-closure list starts with it. Semver API, a partner game signs off on changes |
| `regia_world_geom` | 0a (Foundation; no ECS, GPU or platform crate) | `regia_detsim`, `regia_phys_core` (the `geom::TerrainHeight` impl, ADR-14207), `serde`, `tracing`; optional `regia_voxel_core` (feature `d2_voxels`, ADR-16872) | none | GPU-free, ECS-free world-geometry query and cooked storage in i32 mm (shape: work item D-03's spec). Semver API, the partner games sign off on changes |
| `regia_rules` | 0a (Foundation; no ECS, GPU or platform crate) | `regia_detsim`, `serde`, `thiserror`, `tracing`; dev-only `serde_json` for the existing round-trip test | none; existing serde/thiserror/serde_json are MIT OR Apache-2.0 and tracing is MIT; internal crate uses the workspace license | S-14 match modes, objectives, CTF, KOTH, match flow, playlists and sessions, moved without computation changes (ADR-8239); re-exported by `regia_framework::rules` |
| `regia_nav_det` | 0a (Foundation; no ECS, GPU or platform crate) | `regia_detsim`, `regia_world_geom`, `serde`, `thiserror`, `tracing`; dev-only `ron` and `regia_world_geom` `fixtures` | none; all existing workspace entries (serde, thiserror, ron MIT OR Apache-2.0, tracing MIT); internal crate uses the workspace license | The deterministic navigation (grid, search, flow fields, navmesh, layered tunnels, agents, crowds), moved out of `regia_nav::det` without computation changes so a headless lockstep sim links it without bevy_ecs (ADR-8877); re-exported by `regia_nav` as `det`; a `[[crate]]` row of the lockstep closure |
| `regia_agent_core` | Gameplay (beside `regia_agent`) | `regia_core`, `regia_ecs`, `regia_app`, `regia_platform`, `regia_net`, `regia_render`, `regia_scene`, `regia_audio`, `regia_asset`, `regia_physics`, `crossbeam-channel`, `serde`, `serde_json`, `png`, `toml`, `tracing`; dev-only `regia_test_utils`, `image` | none; all existing workspace entries | The protocol core of the agent server, moved out of `regia_agent` without behavior changes (ADR-17672): wire types, method schema and contracts, error codes, permissions and audit, path confinement, parameter readers, jobs. `regia_agent` re-exports its public modules under their old paths. Internal crate: depend on `regia_agent` |
| `regia_agent_world` | Gameplay (beside `regia_agent`) | `regia_agent_core`, `blake3`, `crossbeam-channel`, `png`, `regia_ai`, `regia_app`, `regia_asset`, `regia_audio`, `regia_core`, `regia_detsim`, `regia_ecs`, `regia_framework`, `regia_gen`, `regia_net`, `regia_physics`, `regia_pick`, `regia_platform`, `regia_procgen`, `regia_quick`, `regia_render`, `regia_scene`, `regia_sculpt`, `regia_terrain`, `regia_vfx`, `regia_world`, `regia_world_geom`, `ron`, `serde`, `serde_json`, `tracing` | none; all existing workspace entries | Agent methods of one area, moved out of `regia_agent` without behavior changes (ADR-17672): terrain, world, procedural and scene-building methods. `regia_agent` registers them and re-exports the public modules under their old paths. Internal crate: depend on `regia_agent` |
| `regia_agent_sim` | Gameplay (beside `regia_agent`) | `regia_agent_core`, `regia_ai`, `regia_animation`, `regia_app`, `regia_asset`, `regia_core`, `regia_detsim`, `regia_ecs`, `regia_feel`, `regia_fluid`, `regia_framework`, `regia_nav`, `regia_phys_core`, `regia_phys_gpu`, `regia_physics`, `regia_procgen`, `regia_render`, `regia_scene`, `regia_terrain`, `serde`, `serde_json`, `toml`, `tracing` | none; all existing workspace entries | Agent methods of one area, moved out of `regia_agent` without behavior changes (ADR-17672): physics, vehicle, animation, fluid and navigation methods. `regia_agent` registers them and re-exports the public modules under their old paths. Internal crate: depend on `regia_agent` |
| `regia_agent_render` | Gameplay (beside `regia_agent`) | `regia_agent_core`, `regia_2d`, `regia_animation`, `regia_app`, `regia_asset`, `regia_core`, `regia_ecs`, `regia_fluid`, `regia_framework`, `regia_matgraph`, `regia_pick`, `regia_platform`, `regia_render`, `regia_scene`, `regia_terrain`, `regia_ui`, `regia_vfx`, `regia_world_geom`, `serde`, `serde_json`, `tracing`, `wgpu` | none; all existing workspace entries | Agent methods of one area, moved out of `regia_agent` without behavior changes (ADR-17672): camera, light, material and draw-inspection methods. `regia_agent` registers them and re-exports the public modules under their old paths. Internal crate: depend on `regia_agent` |
| `regia_agent_play` | Gameplay (beside `regia_agent`) | `regia_agent_core`, `crossbeam-channel`, `regia_2d`, `regia_app`, `regia_asset`, `regia_audio`, `regia_core`, `regia_ecs`, `regia_feel`, `regia_framework`, `regia_input`, `regia_media`, `regia_nav`, `regia_net`, `regia_physics`, `regia_platform`, `regia_procgen`, `regia_render`, `regia_scene`, `regia_terrain`, `regia_tune`, `regia_ui`, `regia_vfx`, `regia_world_geom`, `regia_xr`, `ron`, `serde`, `serde_json`, `thiserror`, `toml`, `tracing`, `wgpu` | none; all existing workspace entries | Agent methods of one area, moved out of `regia_agent` without behavior changes (ADR-17672): play, input, UI, audio and session methods. `regia_agent` registers them and re-exports the public modules under their old paths. Internal crate: depend on `regia_agent` |
| `regia_agent_content` | Gameplay (beside `regia_agent`) | `regia_agent_core`, `blake3`, `png`, `regia_animation`, `regia_app`, `regia_asset`, `regia_configurator`, `regia_core`, `regia_crash`, `regia_ecs`, `regia_framework`, `regia_handoff`, `regia_physics`, `regia_platform`, `regia_render`, `regia_scene`, `regia_telemetry`, `regia_terrain`, `regia_update`, `regia_viewer_pack`, `regia_viewer_view`, `ron`, `serde`, `serde_json`, `thiserror`, `toml`, `tracing` | none; all existing workspace entries | Agent methods of one area, moved out of `regia_agent` without behavior changes (ADR-17672): asset, project, product-viewer and report methods. `regia_agent` registers them and re-exports the public modules under their old paths. Internal crate: depend on `regia_agent` |
| `regia_voxel_core` | 0a (Foundation; no ECS, GPU or platform crate) | no Regia crate; `blake3`, `thiserror` | none; both are existing workspace entries (blake3 CC0-1.0 OR Apache-2.0, thiserror MIT OR Apache-2.0); internal crate uses the workspace license | The integer voxel field of spec 122 (ADR-8116, ADR-12517): 8³ bricks with shared copy-on-write storage, fixed-point carve/fill/paint with sphere, capsule and box, threaded apply with a thread-count-independent result, the `VXOL` v1 op log and replay, `field_hash` and the per-voxel state term, and the `.voxfield` v1 codec (ADR-16833). Used by `regia_cli` (`regia voxel`), `regia_project_upgrade`, `regia_asset_pipeline` (a `Volume` mesh layer's file), `regia_agent` (fuzz targets) and `xtask` (format fingerprint). `#![forbid(unsafe_code)]`, no float; a `[[crate]]` row of the lockstep closure. 0.x API until partner game adopts it, then semver; partner game signs off on changes (spec 122 § 18) |
| `regia_alembic` | 0a (Foundation; no ECS, GPU or platform crate) | no Regia crate; `thiserror` | none; existing workspace entry (MIT OR Apache-2.0); internal crate uses the workspace license, its ported files stay MIT | Reader and writer of Alembic archives in the Ogawa container (ADR-17180): object hierarchy, transforms, polygon meshes, curves, points, time sampling. An out-of-process tool links it without the engine. Reads are bounded and never panic. No format version of the engine is involved |
| `regia_feel` | 0a (Foundation; no ECS, GPU or platform crate) | `serde`, `ron` | none; existing workspace entries (serde and ron are MIT OR Apache-2.0); internal crate uses the workspace license | Feel recordings (`.feelrec` v1), tolerance specs (`.feeltol.ron` v1) and the deterministic comparison of two runs into a byte-stable report; JSON is written by hand so no `serde_json` dependency (ADR-14443) |
| `regia_style` | 0a (Foundation; no ECS, GPU or platform crate) | no Regia crate; `serde`, `serde_json`, `ron`, `tracing`; optional `egui` and `resvg` (feature `egui`) | none; all existing workspace entries (serde, serde_json, ron, egui and resvg MIT OR Apache-2.0, tracing MIT); internal crate uses the workspace license; the compiled-in icons and fonts are listed in `docs/asset-licences.toml` | Regia's look for applications, without the editor (ADR-16640): the brand design tokens and their resolver and contrast gate, the type scale and metrics, the line icons (feature `icons`) and the brand fonts (feature `fonts`), both on by default; feature `egui` adds the buttons, text field, banner, icon textures and text styles. `regia_ui` links it with no feature and `regia_editor` with `egui`; both re-export it at their old paths. `cargo xtask check-layers` checks the resolved tree with and without `egui` |
| `regia_tune` | 0a (Foundation; no ECS, GPU or platform crate unless `ecs` is on) | `tracing`; optional `bevy_ecs` (feature `ecs`, not default) | none; tracing is MIT and bevy_ecs is MIT OR Apache-2.0, both already in the workspace | Live dials (ADR-16389, spec 146): shipped baseline, tick-queued overlay, `.tune.ron` v1. No panel. Not in the lockstep closure. Features `dev`, `ecs`, `lua` (the `lua` feature links no scripting runtime). |
| `regia_dylib_platform` | 0b (Platform; no Regia crate) | `wgpu`, `winit`, `cosmic-text`, `kira`, `symphonia`, `cpal`; `gilrs` except on Android | none; all existing workspace entries, taken with the workspace features | Shared library with the third-party platform stack, linked by `regia_dylib` under `client` so that each library stays below the Windows export limit (ADR-16806, specs/20 § 1). Reached only through `regia_dylib`, so a build that links `regia` statically, as a packaged game without `hot-reload` does, does not contain it. Checked by `cargo xtask check-exports` |
| `regia_pins` | 0a (Foundation; no ECS, GPU or platform crate) | `base64`, `ring`, `rustls-pki-types`, `rustls-webpki`, `serde`, `serde_json`, `thiserror`, `x509-parser` | none; all were already in the lock | Pinned SHA-256 digests of build-time native downloads (`pins/native-pins.sha256`) and the offline sigstore check of that list (ADR-16774, spec 21 § 9.3). A build dependency of `regia_dlss` (feature `sdk`) and a dependency of `xtask`; no shipping crate links it. |

The `libm` pin is exact (`=`), not the usual caret: a patch release of `libm` could change the bits of a
transcendental and desync a lockstep match across builds. Bumping it is a sim-version change (ADR-8012 A-4, Stage B
rules). Neither crate may gain a dependency on `bevy_ecs`, `wgpu` or `regia_platform`; the layer check
(`xtask/src/layers.rs`) gets their rows when they are created.

`regia_detsim` exists since work item F-01 (ADR-8013): `math`, `tick` and the FTZ/DAZ guard `fpu`; its only dependency is `libm`
(the workspace entry is now `=0.2.16`). `serde` and `tracing` join when a module needs them. The lockstep-closure list is
`docs/ci/lockstep-closure.toml`. Work item S-07 (ADR-8079) adds the hover step, `ballistic`, `site_physics` and `lowg`, and a
`serde` feature (off by default, no dependency of its own: `serde = []`) that switches on serde derives for the hover
parameters and state; `serde` itself is a required dependency of the crate (the desync hash, ADR-8047).
ADR-8085 adds `float` (`det_min`, `det_max`, `det_clamp`, `canonical`: portable zero and NaN sign), no new dependency.
Since work item F-04 (ADR-8047) it also has `hash`, the per-system desync hash, and depends on `serde` (`serde_json` for tests
only).

Work item S-09 (ADR-8152) adds `regia_detsim::ai`, the deterministic AI core (a partner game's `AiRng`, schedule and utility scorer), and
with it the `serde` and `tracing` dependencies (workspace entries, no new crate in the tree). `regia_ai` depends on
`regia_detsim` to re-export the core as `regia_ai::det`.
Gap AI-7 (ADR-8609) adds `ron` (workspace entry, MIT OR Apache-2.0, already in the tree through every RON format
crate) to `regia_detsim` for `UtilityCatalogue::from_ron_str`, the `.detutility.ron` parser a headless sim calls
without an asset system.

### `regia_phys_core`: the physics v2 deterministic core (ADR-14144)

| Crate | Layer | Depends on | New external dependency | Notes |
|---|---|---|---|---|
| `regia_phys_core` | 0a (Foundation; no ECS, GPU, platform or engine crate, no bevy, no rapier) | `libm` (exact pin), `serde`, `tracing`, all workspace entries | none | `Mode::{Strict, Fast}`, the `DetMath` providers (`PinnedLibm`, `PortableTrig`), and `float`, `fpu`, `math`, `state` and the word mix of `hash` moved out of `regia_detsim` with their bits unchanged; `regia_detsim` depends on it and re-exports those modules at their old paths. A lockstep-closure crate. Spec 142. |

`regia_detsim`'s `fp-test-hooks` feature forwards to `regia_phys_core/fp-test-hooks`. The det-golden bundle
vendors the crate beside `regia_rules` (`cargo xtask det-golden stage`).

`regia_world_geom` exists since work item W-01 (ADR-8050): Stage A `compat` (a partner game's tunnel layout, meshers, floor query,
heightfield sampler and loaders, copied as-is). Its dependencies are `serde`, `serde_json` (the baked `partner-tunnels/1`
file) and `tracing`, all workspace entries already; `regia_detsim` joined with ADR-8166 (libm trig and `det_*`
min/max/clamp in the copied code). Its `fixtures` feature (off by
default) compiles a partner game's map layouts as test data. It is on the lockstep closure and in the layer table (0a).
Work item W-06 (ADR-8112) adds the meshlayers formats and the cook's canonical half: `regia_detsim` (`sqrt_f64` in the
cook's strip measure), `ron` (the source documents), `postcard` (the cooked file), `blake3` (`content_hash`) and
`thiserror`, all workspace entries already; no new external crate.
Since ADR-8167 it has one dev-dependency, the workspace's pinned `libm` (=0.2.16, MIT OR Apache-2.0, already a
`regia_detsim` dependency), for the test that compares `regia_detsim::math` with the libm functions a partner game's math calls.
Work item W-14 (ADR-8291) reads that cooked geometry from `regia_terrain`: `regia_world_geom` is a runtime dependency
there (the `fixtures` feature stays on the dev-dependency). No new external crate, and no second triangle store.
Work item W-25 (ADR-8416): `regia_audio` depends on `regia_world_geom` with `stage_b` (layer 0a under layer 2) for
sound over cooked portals (`GeomSoundField`); `regia_agent` gains it as a dev-dependency with `fixtures`. No new
external crate.
Work item F-03 (ADR-8081) adds the workspace `glam` to `regia_detsim` as a **dev-dependency only**: the
planted SIMD scenario of the det-golden runners lives in the crate's tests; `src/` still has no glam (det-scan).

S-18 (ADR-8151): `regia_detsim` now uses the already-approved workspace `tracing`
(MIT) for harness steps, snapshots, arena steps and soak/profile spans. No new
external package or version is introduced; the A-5 dependency boundary is unchanged.

Work item S-16 (ADR-8154) adds `regia_detsim::fog` (team visibility) and `regia_detsim::los` (the line-of-sight hook), with no new
dependency. `regia_framework` depends on `regia_detsim` for the per-viewer sim-bridge filter `regia_framework::fog_view`.

ADR-8555 makes `serde` (workspace entry, MIT OR Apache-2.0, already in the
tree) a normal dependency of `regia_detsim` for the avoidance settings data (`OrcaSettings`, `OrcaSolver`,
`OrcaSegment`), and `serde_json` (workspace entry, MIT OR Apache-2.0) a dev-dependency for their round-trip test. No
new crate enters the lockfile.

C-09 / ADR-8062: `regia_cli` reuses the workspace's existing `regex` dependency
(MIT OR Apache-2.0) for configurable package hygiene expressions. No new resolved
third-party package or version is introduced; expressions use bounded compilation.

### Terrain source readers (ADR-8063, C-20)

`regia_terrain` now uses the existing workspace `serde_json` (MIT OR Apache-2.0)
and `png` (MIT OR Apache-2.0) packages at runtime for count-based authoring inputs
and CPU overview encoding. `png` was already its dev dependency. No package,
version or new license is introduced; cooked asset formats are unchanged.
The workspace's existing `serde_json/float_roundtrip` feature is required here:
`schema2_decimal_tokens_round_directly_to_f32` pins a decimal just above a binary32
midpoint, including optional origin fields, to reject accidental f64-first parsing.
ADR-8146: `regia_net` depends on `regia_detsim` (the float-environment guard `regia_net::lockstep` calls before it hands
out a frame) and the dev-only `regia_net_soak` does too (its lockstep sample simulation steps through `math` and `float`).
Both are workspace-internal edges: no new third-party crate, and the lockfile gains only those two entries.

`regia_cli` names the existing workspace `flate2` directly (ADR-8035): `regia logs triage` inflates
deflate ZIP members of tester uploads in memory. The crate was already in the CLI's graph through
`regia_viewer_pack`'s `cook` feature, so the lockfile, `deny.toml` and the notices do not change.

C-14 / ADR-8429: `regia logs perf-gate` uses the existing workspace `toml` and `serde_json`
packages already depended on by `regia_agent`. No new crate, version or license.
ADR-8483 adds the workspace `serde` (MIT OR Apache-2.0, already in the tree) as a dependency for `rng::DetRng` and
`fixed::{Mm, Mm2}`, and `serde_json` (MIT OR Apache-2.0) as a dev-dependency for their round-trip tests; the det-golden
bundle (`xtask/src/det_golden.rs` `bundle_manifest`) lists both.

CT-16 / ADR-8348: `regia_cli` gains a direct edge to the workspace's existing `flate2` 1
(MIT OR Apache-2.0, default `miniz_oxide` backend) to decode ZIP deflate entries and gzip
streams during final-artifact audits. It was already in the `regia_cli` build graph through
`regia_asset_pipeline`; no new resolved package or version is introduced.

`regia_framework` depends on the workspace crate `regia_detsim` (ADR-8550) for `det_hover`, the hover hulls in an ECS app;
no external crate enters the graph (`libm` and `serde` are already in it). `regia_detsim` itself stays ECS-free.

ADR-8551 adds `ground_vehicle` to `regia_detsim` (kinematic tracked and wheeled models), no new external dependency, and
gives `regia_physics` a path dependency on `regia_detsim` (a Foundation crate, allowed by the layer check):
`regia_physics::vehicle_track` steps through `regia_detsim::ground_vehicle::tracked`.

ADR-8194 pins the existing serde_json dependency to `=1.0.151`, retaining `float_roundtrip` for all
workspace consumers. The lockstep runtime closure resolves `alloc,default,float_roundtrip,raw_value,std`; the
`regia_world_geom` parser-policy integration test checks inherited requirements and resolved graphs.
No dependency is added. Explicit `alloc` and `raw_value` retain features already enabled by the
integrated build. Both a partner game workspaces must use the same version/features with float_roundtrip ON.

### Optional standard-log archival (ADR-11291)

`regia_core::log::AsyncFileOptions::zstd` reuses the installed `zstd` program already used by
`regia_release_chunks`; no crate dependency or linked native library is added. The zstd project's
permissive license option is BSD-3-Clause (https://github.com/facebook/zstd/blob/dev/LICENSE).
This is opt-in: standard logging does not require the program. Missing or failed compression
preserves the original session log and increments `archive_failures`. Compression runs on the
file worker with one zstd thread, outside event producers.

### Optional parity diagnostic executable (ADR-11298)

`regia package parity --system-trace` invokes an installed Linux `strace` with descriptor-path
and kill-on-exit support. It is an optional external program, not a Cargo dependency, linked
library or bundled executable. The [project](https://strace.io/) identifies its executable as
LGPL-2.1-or-later; no implementation is incorporated. Only its
[user-facing manual](https://man7.org/linux/man-pages/man1/strace.1.html) defines the invocation.
Without it, process tracing fails closed; ordinary asset tracing and PNG parity remain available.

ADR-11497: `regia_project_upgrade` (workspace code, MPL-2.0) shares existing project
migrators and source-backup selection between desktop tools. It adds no third-party
package; dependencies are existing workspace packages. Its source modules and their inline
regression tests moved from `regia_cli/src` into `crates/regia_project_upgrade/src` (ADR-1485).

ADR-11497 verification: `regia_release_chunks` uses the already-approved workspace
`tracing` (MIT) for the source archive span; no registry crate or version is added.

Audio timing patch (ADR-11063): the existing vendored kira 0.12.5 (MIT OR Apache-2.0,
used under MIT) additionally applies fixed immediate zero-duration parameter changes to
both interpolation endpoints. This removes an implicit chunk ramp from no-fade bus levels;
see `vendor/kira/REGIA-PATCHES.md`. No new dependency or version change.

The native boot splash (ADR-13209) uses packages already in the platform dependency graph.
On Linux, x11-dl 2.21 (MIT) borrows the XCB connection, x11rb 0.13 (MIT OR Apache-2.0)
submits checked image requests, wayland-client 0.31 (MIT) submits a shared-memory buffer,
and the existing libc bindings create its anonymous backing file. Windows uses the workspace
windows-sys 0.61 (MIT OR Apache-2.0) GDI bindings.

The scene prepare record uses the renderer's existing `wgpu-types 30` (MIT OR Apache-2.0) directly for serializable pipeline state. Its version follows wgpu. It enables serde on the descriptor types. Naga's deserialize feature reads the recorded shader IR and the packaging feature `prepare-record` enables serialization (ADR-13206).

### Advisory and yanked-crate update for v0.8.3 (2026-12-06, ADR-13670)

- **`snow` 0.10.0 → 0.10.3** (`Apache-2.0 OR MIT`, workspace requirement `0.10.3`): fixes **RUSTSEC-2026-0626** (`HandshakeState` error rollback now restores `CipherState` key and nonce). Upgrades its RustCrypto transitive subtree to the 0.11/0.12 generation: `aead` 0.6.1 (`MIT OR Apache-2.0`), `blake2` 0.11.0 (`MIT OR Apache-2.0`), `chacha20poly1305` 0.11.0 (`Apache-2.0 OR MIT`), `cipher` 0.5.2 (`MIT OR Apache-2.0`), `curve25519-dalek` 5.1.0 (`BSD-3-Clause`), `fiat-crypto` 0.3.0 (`MIT OR Apache-2.0 OR BSD-1-Clause`), `inout` 0.2.6 (`MIT OR Apache-2.0`), `poly1305` 0.9.1 (`Apache-2.0 OR MIT`), `universal-hash` 0.6.1 (`MIT OR Apache-2.0`), and adds `cmov` 0.5.4 (`Apache-2.0 OR MIT`) and `ctutils` 0.4.9 (`Apache-2.0 OR MIT`).
- **`curve25519-dalek` 4.1.3 → 5.1.0** (`BSD-3-Clause`, via `snow` 0.10.3): directly fixes **RUSTSEC-2026-0620** (AVX-512 backend scalar multiplication bug affecting `1.1.0–5.0.0`); no `deny.toml` ignore is needed.
- **`pin-project-lite` 0.2.17 → 0.2.19** (`Apache-2.0 OR MIT`): replaces yanked `0.2.17` (pulled via `zbus`/`async-broadcast` and async crates).
- **Removed duplicates:** upgrading `snow` eliminates five older RustCrypto 0.10 duplicate versions (`block-buffer` 0.10.4, `chacha20` 0.9.1, `cpufeatures` 0.2.17, `crypto-common` 0.1.7, `digest` 0.10.7) plus `generic-array` 0.14.7 and `opaque-debug` 0.3.1, clearing their five `deny.toml` `[bans] skip` entries and `docs/ci/duplicate-deps.txt` rows.
- **`deny.toml` unmaintained scope:** `[advisories]` explicitly sets `unmaintained = "workspace"` (matching cargo-deny 0.22's default) and drops the five unmatched transitive `unmaintained` ignores (`RUSTSEC-2024-0436` `paste`, `RUSTSEC-2026-0192` `ttf-parser`, `RUSTSEC-2026-0370` `zvariant`, `RUSTSEC-2026-0371` `zbus_names`, `RUSTSEC-2026-0372` `zvariant_derive`). All five crates remain transitive-only dependencies in `Cargo.lock` (none is a direct workspace dependency). Vulnerabilities and yanked crates remain denied across the entire transitive graph.

ADR-13300: `regia_editor` reuses the workspace's existing `regex` dependency (MIT OR Apache-2.0) for the Outliner's
batch rename (regular-expression search and replace). No new resolved third-party package or version is introduced;
patterns compile with a 1 MiB size limit. Editor only, never a runtime crate's dependency.

### Optional physical-play proof host (ADR-12145)

`regia play-gate physical` checks these Linux host tools before creating its output directory.
Install them separately on the proof host; they are not vendored, linked, or bundled with Regia
or a shipped player. Other CLI commands do not require them. A standard system XKB include
database must also be available to Sway. The native virtual keyboard uses the existing `libc`
dependency; no Cargo dependency or lockfile change is introduced.

| Host tool | Purpose | License / source |
|---|---|---|
| Sway | Owned headless Wayland compositor with pixman rendering. | [MIT](https://raw.githubusercontent.com/swaywm/sway/master/LICENSE) |
| wlrctl | Relative pointer motion, vertical wheel axis and mouse clicks. | [MIT, upstream license distributed by Debian](https://sources.debian.org/src/wlrctl/0.2.2-2/LICENSE/) |
| grim | PNG capture of the private compositor output. | [MIT](https://raw.githubusercontent.com/emersion/grim/master/LICENSE) |

Browser game foundation (ADR-11302): `regia_core` reuses the workspace-pinned
`wasm-bindgen =0.2.129` (MIT OR Apache-2.0) for the browser performance-clock import,
and enables the existing UUID dependency's `js` entropy feature on wasm only.
`regia_ecs` enables the existing Bevy reflection `web` feature on wasm, which enables
`bevy_platform/web` for browser time and task integration. No new crate, version,
license, native feature or toolchain is introduced. The browser clock is original
Rust code; native `clock::Instant` is exactly `std::time::Instant`.
`regia_platform` also reuses the same wasm-only workspace `wasm-bindgen` and
`web-sys` bindings (MIT OR Apache-2.0) for browser URL/locale/canvas services.
Its native-only arboard dependency is excluded from wasm. The platform seam does
not reinterpret synchronous filesystem mounts as network fetches.
The native Rust driver for the `regia_app` browser_frames fixture uses its existing
regia_test_utils dev dependency. Criterion and that native harness are target-scoped
to non-wasm builds: they pull the native game/editor test closure, not browser runtime
code. The wasm example reuses workspace wasm-bindgen and wasm-bindgen-futures only;
its browser driver is a native Rust integration test. No dependency version changes.
The wasm renderer reuses wgpu 30's existing `webgl` and
`fragile-send-sync-non-atomic-wasm` features (MIT OR Apache-2.0), target-scoped to
wasm. This is the upstream single-thread ECS resource compatibility bridge, not
permission to transfer browser GPU handles to workers. Native wgpu features are
unchanged, and browser rendering remains unaccepted until runtime/capability tests.
The hello_window and arena wasm dependency recipes reuse `regia` with native
agent defaults disabled and `client` enabled; native recipes retain defaults.
hello_window reuses the existing pinned bindings for its Rust async export and
CustomEvent capture notifications. The clear-surface module also reuses those
bindings for canvas ownership. No new external crate is introduced. The shared
native browser driver uses std and the existing regia_test_utils unique profile
helper. Browser streaming refusal is a Kira target limitation, not a dependency bump.

Browser asset preload (ADR-11302) reuses workspace js-sys/wasm-bindgen-futures (MIT/Apache-2.0) and web-sys's existing URL/Response/ReadableStream bindings only on wasm; no external crate/version is added. PreloadedMount is original std-only read-only VFS storage.
Browser game content (ADR-17446) adds web-sys's existing Cache, CacheStorage, AbortController and Headers bindings to the same wasm-only edge of `regia_platform`; the Web Locks API is called by name, because web-sys has it only behind its unstable cfg. No external crate/version is added.

The hello_window Rust browser probe reuses js-sys plus web-sys DOM/input/canvas bindings (MIT/Apache-2.0) on wasm only. Its HTML is a minimal platform loader; test algorithms and synthetic Gamepad objects are built in Rust.

WebAudio activation controls (ADR-11302) reuse wasm-bindgen/js-sys/web-sys (MIT/Apache-2.0) on wasm only. The existing Kira MIT/Apache-2.0 fork gains a 13-line wasm output-stream accessor, retaining its SendWrapper thread checks. No external version, native backend or codec is changed.

The wasm reflection/platform feature activates the already locked web-time crate (MIT OR Apache-2.0) for Bevy's own browser task timing. Cargo.lock was resolved on the test machine; this bring-up changes dependency edges only, with no external version bump. The regia_ui browser fallback uses existing embedded Inter/Noto assets and adds no font dependency.

Browser audio activation and input (ADR-11330): `regia_audio` adds wasm-only edges to the existing
workspace `wasm-bindgen-futures` (MIT OR Apache-2.0) to await `AudioContext.resume()`, and more
`web-sys` features (DOM events, document, button) on its existing wasm `web-sys` edge. `regia_input`
adds wasm-only edges to the existing workspace `wasm-bindgen`, `js-sys` and `web-sys` (all MIT OR
Apache-2.0) for page listeners and the Gamepad API. No new crate, version, license or native
dependency; on wasm the input plugin gives gilrs an empty context instead of polling the browser.
Its trusted browser test adds native-only `regia_audio` dev-dependency edges to the existing workspace
`tungstenite` 0.30 (MIT OR Apache-2.0, `handshake` only, loopback DevTools WebSocket client, no TLS) and
`serde_json` (MIT OR Apache-2.0) to drive headless Chrome's DevTools protocol; nothing ships in the
engine, and the probe example's extra wasm `web-sys` features (`AnalyserNode`, `AudioNode`,
`AudioDestinationNode`, `DomRect`, `Location`) are dev-only.

Browser game packaging host tools (ADR-11454, spec 141 § 2): no new Cargo dependency.
The existing workspace-locked `wasm-bindgen-cli` (MIT OR Apache-2.0) must match the
wasm-bindgen library; Binaryen `wasm-opt` version_133 (Apache-2.0) optimizes shipping
modules; the `brotli` command (MIT) supplies quality-11 transfer measurements and
encodings. Shipping startup validation uses externally installed Chromium
(main-project BSD-3-Clause, with its own third-party notices), or a user-supplied
Chrome installation under its vendor terms, via `REGIA_HEADLESS_CHROME`.
No browser, optimizer, encoder binary or third-party source is redistributed in the
package or added to the Rust dependency graph. Generated HTML/module resources
remain the narrow platform-resource exception of ADR-11301.

**getrandom 0.4 `wasm_js` feature for `regia_net` on wasm32 (ADR-11331).** `regia_net` enables `getrandom` 0.4's
`wasm_js` feature (dependency alias `getrandom_04`, target `cfg(all(target_arch = "wasm32", target_os = "unknown"))`
only), so snow's Noise handshake draws browser entropy from `crypto.getRandomValues` (MIT OR Apache-2.0; same 0.4.3
snow 0.10.3 and rand 0.10 already lock; no new crate). The alias follows the getrandom version snow links: bump both
together, or the wasm32 build stops with a `compile_error!`. Native targets are unchanged. A denied `getRandomValues`
returns an error and the handshake fails closed.

**`regia_net` browser and gateway edges (ADR-11331, ADR-11350).** No new crate. On
`cfg(all(target_arch = "wasm32", target_os = "unknown"))` only: `wasm-bindgen`, `js-sys` and `web-sys` (workspace
pins; features `BinaryType`, `CloseEvent`, `Event`, `EventTarget`, `MessageEvent`, `WebSocket`) for the browser
WebSocket binding, and `uuid`'s `js` feature (the same uuid regia_core links; uuid 1.27 refuses to build for
wasm32-unknown-unknown without a randomness source). The optional `web-gateway` feature adds the workspace
`tungstenite` (default features off, `handshake`), the same crate and pin the agent server links. Dev-only:
`rustls` 0.23 (`ring`, `std`, `tls12`, default features off) and `rcgen` 0.14 for the TLS-terminated WSS gateway test,
the same pins and features as `regia_asset`'s and `regia_crash`'s TLS tests; the workspace `ring` (SHA-256 of the
test certificate key for Chrome's SPKI pin) and `serde_json` (the `web.network_status` shape check).

**`wtransport` 0.7.2 for `regia_net`'s `web-transport` feature (ADR-11331 item 5, ADR-11350).** New
crate, optional, off by default, never on wasm32: the browser gateway's HTTP/3 WebTransport endpoint
(`regia_net::web::WtEndpoint`). `wtransport` and `wtransport-proto` are MIT OR Apache-2.0, pure Rust, no build script;
`default-features = false, features = ["ring"]` (no `self-signed`, no aws-lc). It runs on the quinn 0.11 and rustls
0.23 already in the graph (it adds quinn's `runtime-tokio` beside `runtime-smol`) and on the workspace `tokio`
(MIT; until now regia_cli only), which the feature also enables. New crates in Cargo.lock: `wtransport`,
`wtransport-proto`, `octets` 0.3 (BSD-2-Clause), `httlib-huffman` 0.3 (MIT), `rustls-native-certs` 0.8
(Apache-2.0 OR ISC OR MIT; with its platform helpers `openssl-probe` on Linux, `security-framework` on macOS,
`schannel` on Windows, all Rust) and a second `pem` major (3.x, MIT, beside 4.0). The audit (session 1) is in
ADR-11331 item 5. `cargo deny check` is owed to the lead (no build host has cargo-deny); the `pem` 3.x duplicate needs
its `[bans] skip` line in deny.toml with the exact locked version.

Physics v2 ragdoll facade (ADR-14307, ADR-14403): `regia_physics` depends on the existing workspace
crates `regia_phys_core` and `regia_animation`. The core remains independent of engine types and has
no `regia_core` development dependency. These edges add no external library or license; the Jolt-ported
files retain MIT notices, and the engine facade retains the workspace license.

### Animation dynamics core dependency (ADR-14316, ADR-14419)

| Internal edge | Purpose | License and version impact |
|---|---|---|
| `regia_animation` → `regia_phys_core` | Independent Strict animation-layer worlds, scalar transforms, public body/joint control, deterministic wind sampling and existing inertia conditioning | Existing workspace package under the workspace MPL-2.0 license; its permissive source notices remain intact. No new external crate or version change. |

The isolated numeric verifier in `docs/evidence/animation-dynamics/verify` directly uses the existing internal `regia_animation`, `regia_app`, `regia_core`, `regia_phys_core`, and `regia_scene` crates (MPL-2.0). It references the committed example and acceptance-test files, adds no registry dependency or version, and does not change any engine crate dependency.
- **`serde_json` `=1.0.151` → `=1.0.157`** (`MIT OR Apache-2.0`, ADR-13973 amending ADR-8194): fixes **RUSTSEC-2026-0649** (`RawValue` deserialization from `Map` skipping JSON validation) and **RUSTSEC-2026-0650** (`Value` parsing stack overflow via nested `$serde_json::private::RawValue`), keeping features `alloc`, `float_roundtrip`, `raw_value` unchanged with no other lockfile changes. Both partner game workspaces must align to `=1.0.157` with the same feature set.

### `regia_update`: a game's self-update without network code (ADR-14442)

`regia_update` (layer 3, gameplay) verifies a signed update manifest against the keys and signing context the game
passes in, decides whether a release should be installed, checks a downloaded archive's size and SHA-256, and
unpacks `.tar.gz` and `.zip` archives under name rules that hold on Windows, macOS and Linux alike. Its `fetch`
module (ADR-14791) checks a release source on a thread of its own and downloads artifacts with resume and a SHA-256
check through `regia_asset::content::HttpClient` (`regia_asset` with default features off and `content-http` on: ureq
with rustls for `https://`, `std::net` for loopback `http://`), so there is one HTTP stack in the engine. Nothing in
it names a host, a repository, a product string or a credential; the game passes all of them. It starts no process;
installing is a later crate's job. The `regia` umbrella re-exports it as `regia::update` behind the `update` feature,
off by default and not part of `client`; that feature now brings ureq and rustls with it. Its own features:
`signing` adds the release side (key generation, manifest writing and signing), `github` adds `GitHubReleases` (and
a `serde` edge for the typed release list), `test-support` adds a loopback test server. New crates in the graph:
`tar` and `filetime` (§ 1).

The install side (ADR-14850) adds `Install` (staging, a journaled swap, probation, rollback with a remembered bad
version), `mode()` (check-only under stores, Steam, Flatpak, Snap, AppImage, system prefixes, mobile and macOS
bundles), the opt-in dedicated-server start hook `server::at_start`, and `UpdatePlugin` with the `Updates` resource.
New edges, no new crate in the graph: `regia_update` → `regia_app` (already built through `regia_asset`) and
`tracing`; `regia_agent` → `regia_update` (the `update.status` and `update.check` methods, same layer); `regia_cli` →
`regia_update` with `signing` (`regia update keygen|manifest|verify`). `test-support` now turns on `signing`.

ADR-15217: `regia_templates` depends directly on `miniz_oxide` `=0.9.1` (MIT OR Zlib OR Apache-2.0) and `crc32fast` `=1.5.2` (MIT OR Apache-2.0). Both packages and versions were already in the lock (`miniz_oxide` 0.9.1 through `flate2`, `crc32fast` 1.5.2 through `png`). No new resolved package. The direct edge writes starter-pack PNG IDAT bytes with `miniz_oxide` zlib level 9 instead of `flate2`, whose backend changes with crate features.

ADR-16070: `samples/army_bench` depends on `png` 0.18 (MIT OR Apache-2.0, already a workspace dependency) to write the last offscreen frame (`--png`). No new resolved package.

### `regia_perf_contract`: parallel engine service contract benches (ADR-16260)

A dev-only crate (layer `TestOnly`; nothing depends on it) holding a serial reference and a compute-pool run for each of
the nine parallel engine services a large match needs, plus the `perf_contract` binary that `cargo xtask perf-contract`
runs. Its edges are all workspace-internal or already locked: `regia_core` (the compute pool), `regia_phys_core`
(`DetSpatial`, `collide_hulls`), `regia_net` with `default-features = false` (the ECS-free `SnapshotEncoder`), `glam`,
`serde` and `serde_json`, and `mlua` used directly (same pin and features as `regia_script_lua`: `=0.12.2`, `lua51`,
`vendored`, `send`) so the script row times one VM per task without the script host's world wiring. The `mlua` row in
§ 7 still holds: no runtime crate gains `mlua`. The lockfile gains only the crate's own entry.

ADR-16369: `regia_net` depends directly on `miniz_oxide` `=0.9.1` (MIT OR Zlib OR Apache-2.0), the same package and version `regia_templates` pins and `flate2` resolves, so the lock gains one dependency edge and no new resolved package. It raw-deflates a joining client's full snapshot packets in `external_replication` and inflates them, bounded, in `snapshot_delta`'s decoder. Transport only: no deterministic simulation path links it.

### Particle material graphs (ADR-16099)

| Internal edge | Purpose | License and version impact |
|---|---|---|
| `regia_vfx` → `regia_matgraph` | A `.vfx.ron` emitter's `render.graph` names a material graph in the particle domain; `regia_vfx` cooks it (`CookedParticleGraph`) and builds one billboard pipeline per cooked graph | Existing workspace package under the workspace MPL-2.0 license. No new external crate or version change; `regia_matgraph` depends on no editor or asset-pipeline crate, so the runtime layering holds. |

ADR-16413: `regia_ui` depends on `regia_tune` (already in the workspace). No new external crate. The tune crate does not depend on UI.

ADR-16506: `regia_nav` and `regia_ai` depend on `regia_tune` with feature `ecs` (already in the workspace; `bevy_ecs` stays optional on `regia_tune`). No new external crate. `regia_detsim` already depends on `regia_tune` without `ecs`. The tune crate does not depend on navigation or AI.

### `regia_phys_gpu` (ADR-15690, ADR-15740, spec 146)

Non-authoritative tier-1 GPU physics on top of `regia_phys_core`. Workspace member via `crates/*`,
`publish` false (via `publish.workspace = true`), `default = []`, and optional feature
`experimental_gpu_physics` (off by default in `regia_phys_gpu`, `regia_agent`, `regia_internal`,
`regia_dylib`, and the `regia` umbrella, so the default `regia` binary does not compile the GPU physics module).
Always-on workspace dependencies: `regia_phys_core`, `bytemuck`, `serde`, `serde_json`,
`thiserror`, and `tracing`. Optional `experimental_gpu_physics` dependencies: `wgpu` 30,
`regia_render`, `regia_vfx`, and `regia_core`. No new external crate and no licence beyond those
already in the graph.

### `regia_kit`: the gameplay kit (ADR-15326)

`regia_kit` (layer 3, gameplay) is the getting-started gameplay kit of spec 143 § 4.2: movers, triggers, health,
pickups, countdowns and the game state, each raising logic-graph events, plus the `kit::` tasks. Its edges are all
workspace crates, no external package and no new crate in the graph: `regia_core`, `regia_ecs`, `regia_app`,
`regia_scene`, `regia_physics` (ground probes), `regia_input` and `regia_ai` (both `default-features = false`), and
`tracing`; dev-only `regia_test_utils`. `regia_kit` → `regia_ai` is a same-layer edge on the check-layers allowlist
(ADR-15278). The `regia` umbrella re-exports it as `regia::kit` behind the `kit` feature (off by default; it turns on
`logic`). `regia_agent` gains no edge: `play.wait_until` reads the kit's `KitGameState` through reflection.

### `regia_eject_proof`: the logic eject proof (ADR-15359)

`regia_eject_proof` is a test-only workspace crate: its build script runs the logic eject generator over a corpus of
graphs and the crate compiles the generated modules, so the tests can step the interpreter and the ejected code
side by side. Its edges are all workspace crates, no external package and no new crate in the graph: `regia_ai`
(`default-features = false`) and `regia_kit`, each both a dependency and a build dependency (the build script
compiles and ejects the graphs), and dev-only `regia_app`, `regia_core`, `regia_ecs`, `regia_scene` and
`regia_test_utils`. No crate depends on it. The build dependencies cost one host build of `regia_ai` and
`regia_kit` whenever this crate is built.


Eject tooling placement (ADR-15407): `regia_templates` has an optional `logic-eject` feature, enabling
its `regia_ai` dependency with default features off and compiled-metadata support on. The runtime
program API does not require this feature or a Pipeline dependency. The internal `regia_eject_proof`
crate is `Layer::TestOnly` and uses this feature in both build and normal dependencies. These are
workspace crates under the existing license; no external package is added.

### Hull-scale mesh boolean evaluation (ADR-15389)

`tools/mesh_bool_eval` is an isolated evaluation workspace, outside the engine
workspace. Its ignored `backend/` path is populated from the approved boolmesh
0.2.3 reference or PR #21, under MPL-2.0, for scratch tests only. The evaluation
changes glam from 0.32.1 to 0.33.12; rayon remains optional. No crates.io boolmesh
dependency, second engine glam version, or production backend is introduced.
A proposed fork requires resolution of the explicit lane-specific permission
against the existing MPL port restriction; see ADR-15389.


### Hull-scale mesh boolean core (ADR-15402)

| Dependency | Pin / license | Use | Policy |
|---|---|---|---|
| boolmesh | git `https://github.com/komietty/boolmesh`, rev `0bb5567459b8f9e04fa7d06aa68a7c0506b78caf`; MPL-2.0 | `regia_mesh_bool`, unmodified, default features off; optional rayon, no Bevy | Git retains PR #21's typed empty results and face-source tracking; move to crates.io when a release contains #21. No patch or vendored source. |
| glam | 0.32.1; MIT OR Apache-2.0 | Private transitive boolmesh math | Reviewed duplicate in deny.toml; array-only API isolates it from engine glam 0.33.x. |

`regia_mesh_bool` is a foundation crate with only boolmesh, tracing and thiserror
at runtime. Its plain borrowed arrays and owned output need no ECS or engine
mesh type. It does not join the deterministic simulation closure. The evaluation
workspace above is historical; production uses the unmodified git revision.


The standalone `crates/regia_mesh_bool/fuzz` workspace reuses `libfuzzer-sys
=0.4.13` (MIT OR Apache-2.0, the existing root fuzz harness pin) only for its
cargo-fuzz driver. It is not a dependency of the production crate. Copy the
workspace Cargo.lock into the fuzz directory before a campaign, as for the root
fuzz runner, to retain the adapter's tested dependency versions.

### Hull-scale procedural boolean integration (ADR-15413)

`regia_gen` now depends on the existing foundation crate `regia_mesh_bool`. The
core profiling tests reuse workspace `tracing-subscriber` (MIT). No backend pin,
foreign library, or dependency version changes.

`regia_mesh_bool` directly reuses optional `rayon =1.12.0` (MIT OR Apache-2.0),
already locked through boolmesh, for ordered concurrent operand construction.
The existing `rayon` feature enables both paths; no new version enters the graph.

The optional water strip in `flight_lab` uses the existing workspace crate
`regia_terrain` (MPL-2.0) for its lake, surface query and water renderer.

### Collision cooking geometry reuse (ADR-15487)

`regia_physics` uses the existing workspace `regia_gen` crate (MPL-2.0, Regia's own code) for capped plane clipping. No external dependency, version, or license policy is added.

- `regia_asset_pipeline` directly uses the already-locked `nalgebra =0.35.0` (BSD-3-Clause), `std` only, for the Dem Bones rigid covariance and convex skinning solver (ADR-15489). No Eigen code is linked or ported.

Geometry graph assets (`regia_gen::geometry_graph`, ADR-15480) reuse the existing workspace
`serde_json` dependency (MIT OR Apache-2.0) at runtime; it was already a regia_gen test dependency.
No new package or version is added to the lockfile.

Geometry graph format registration: `regia_project_upgrade` and `xtask` depend on the existing
workspace `regia_gen` crate for the version, schema fingerprint and migrator. This adds no external
package or license; runtime `regia_gen` still has no editor or asset-pipeline dependency.

### Sculpt core (ADR-15486)
`regia_sculpt` is a CPU-only workspace crate for tool and opt-in game mesh sculpting. It uses existing workspace `glam` (MIT OR Apache-2.0), `serde` (MIT OR Apache-2.0), `thiserror` (MIT OR Apache-2.0), `tracing` (MIT) and `blake3` (CC0-1.0 OR Apache-2.0 OR Apache-2.0 WITH LLVM-exception). No new registry dependency. Selected MIT SculptGL and mesh-graph kernels are ported with entries in `docs/ported-sources.toml`; no foreign-language backend or editor/pipeline dependency is added. `regia_agent` gains a direct dependency on this core.

ADR-16813: `regia_asset_pipeline` depends on `png` 0.18 (MIT OR Apache-2.0, already a workspace dependency) to write baked maps row by row, so an 8192 texel map never sits in memory. No new resolved package.

### Facade split and accompanying lockfile updates

The split adds `regia_internal` and `regia_dylib_platform` (MPL-2.0, ADR-15801 and ADR-16806).
The new sample packages are `companion_app`, `companion_app_android`, `fps_kit` and
`fps_kit_android` (MIT-0). All six inherit the workspace version, 0.9.2 at introduction.
The platform dylib reuses the existing platform dependencies. The following resolutions
also changed in the same lockfile.

| Dependency path | Locked packages | License |
|---|---|---|
| Frame output and image import | `exr` 1.74.2 → 1.74.3 | BSD-3-Clause |
| CPU feature dispatch in `exr`, replacing `pulp` | `multiversion` 0.8.1, `multiversion-macros` 0.8.1, `target-features` 0.1.6 | MIT OR Apache-2.0 |
| CLI protocol and derive macros | `rmcp` 3.9.0 → 3.12.0, `rmcp-macros` 3.9.0 → 3.16.0 | Apache-2.0 |
| Time support in `rmcp`, replacing `chrono` | `jiff` 1.1.1, `jiff-core` 1.1.1, `jiff-static` 1.1.1 (optional, lockfile only) | Unlicense OR MIT |
| Text normalization in `rmcp` | `unicode-normalization` 0.1.26 | (MIT OR Apache-2.0) AND Unicode-3.0 |
| USD archive handling (§ 7) | `constant_time_eq` 0.6.2 alongside 0.4.2 | CC0-1.0 OR MIT-0 OR Apache-2.0 |
| USD archive paths and derive macros | `typed-path` 0.12.4 → 0.13.0, `zeroize_derive` 1.5.0 | MIT OR Apache-2.0 |

The workspace minimum for `serde` moved from 1.0.229 to the already locked 1.0.230
(MIT OR Apache-2.0). The optional voice suppressor's six packages are in § 4d and
the `openusd` 0.9.0 and `zip` 9.9.0 upgrades are in § 7.

### `regia_presenter`: show your work (ADR-15799, ADR-16639, ADR-16767)

`crates/regia_presenter` is a desktop-only workspace crate at layer 6 (tools, beside `regia_editor`;
`xtask/src/layers.rs`): the agent pointer, target registry and highlight, caption card and pacing clock that make an
agent's calls visible in an egui app. It depends on `egui` (the workspace pin, GPU/UI coupling group § 2) and, with
its `agent` feature, on `regia_agent` and `serde_json`; its end-to-end test adds the workspace `regia_app` and
`crossbeam-channel` as dev-dependencies. No new external dependency, so nothing changes in `deny.toml` or the
notices. It depends on no editor crate (`tests/no_editor_dependency.rs` walks the workspace manifests over normal and build
edges with every feature on), and no runtime crate may depend on it (the `egui` prefix is runtime-forbidden and
layer 6 is above every runtime layer). It is not in the API-snapshot `STABLE_CRATES` list (new, unstable surface).

Its `record` feature (ADR-16768, off by default) adds the workspace crates `regia_media` with `media-encode` (`rav1e`
and `unsafe-libopus`, both already in the tree through `regia_cli`, ADR-3369) and `regia_core`, and the workspace
`crossbeam-channel` for the bounded picture queue. `tests/record_end_to_end.rs` adds `regia_media` with `av1` (the
decoder) and `regia_test_utils` as dev-dependencies. No new external dependency and no version change: `Cargo.lock`
gains only edges between packages it already lists, and `deny.toml` and the notices stay as they are.

`xtask` has `regia_presenter` (with `agent` and `record`), `egui`, `regia_test_utils` and `crossbeam-channel` as
dev-dependencies (ADR-16955): the tests of `walkthrough --record` film a small app in the test process. The command
itself talks to a release over the agent protocol and does not link the presenter. No new external dependency.

`regia_cli` turns on `regia_media`'s `av1` feature (`rav1d`): `regia walkthrough` reads the pictures of published
recordings (ADR-16989). No new external dependency.

### Program starts and published files (ADR-16852)

Workspace edges only, no new crate in the graph and no new license. `regia_release_chunks` depends on `regia_core` (it was
a development dependency) for `regia_core::program`, which starts the hosting CLI by full path. `regia_editor` depends on
`regia_update` for `release.published_check`; its development dependency turns on `test-support` for the throwaway signer.
ADR-16980: `regia_physics` depends directly on the workspace `blake3` (1.8, CC0-1.0 OR Apache-2.0), already in the lock
through `regia_core` and `regia_asset`. No new resolved package. The edge checks the payload and full-file hashes of
learned cloth weight files (`regia_physics::cloth::learned::weights`); it is not on a deterministic simulation path.
