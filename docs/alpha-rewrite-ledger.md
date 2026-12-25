# Alpha rewrite ledger

Until the v1.0-alpha tag, ADR-14637 lets Regia Engine use libraries in any language (through FFI or as external tools)
and bulk ports outside deterministic simulation paths, so the alpha ships working features sooner. Rust is still the
goal. This file is the debt list: one line per foreign-language library or bulk port, so that after the alpha each one
is rewritten in Rust or kept by its own ADR. A line names the library, its language, where it is used, why it was
chosen over a Rust option, and what a rewrite involves. The rows marked "pre-existing (ADR-1593/1602)" record foreign
code that was already in the workspace under earlier ADRs when ADR-14637 was written; they are listed so the debt is
complete, and their own ADRs still govern them. Platform system bindings (`windows-sys`, `ndk-sys`, `alsa-sys`,
`libudev-sys`, `libdbus-sys`, `wayland-sys` and the like) call the operating system's own APIs and are not listed.

The file is append-only: add a line at the end, and mark a finished rewrite by appending a new line that names the
replacement, never by editing or deleting an old one.

Format: `- <crate/lib> | <language> | <where used> | <why> | <rewrite note>`

- ufbx 0.11 (ufbx C library) | C | `regia_asset_pipeline`, feature `fbx_import` (pipeline only, never in a runtime crate) | no Rust FBX reader covers skinning, blend shapes and animation | pre-existing (ADR-1593/1602); ADR-1602; a Rust FBX reader is a large format project, after the alpha
- meshopt 0.6 (meshoptimizer) | C++ | `regia_asset_pipeline` (LOD simplification, vertex cache and fetch optimization, meshlets), `regia_editor` | the reference mesh optimizer; the glTF meshopt decoders are already ported to Rust | pre-existing (ADR-1593/1602); port the simplifier and optimizers, test against this crate as the reference
- ctt-astcenc 0.6 (ARM astcenc) | C++ | `regia_asset_pipeline` (ASTC texture compression for Android and Apple targets) | the reference ASTC encoder | pre-existing (ADR-1593/1602); a Rust ASTC encoder at astcenc quality is a large project; compare block error against astcenc
- intel_tex_2 0.5 (Intel ISPC Texture Compressor) | ISPC kernels (prebuilt) | `regia_asset_pipeline` (BC1-BC7 texture compression) | fast, high-quality BC encoders | pre-existing (ADR-1593/1602); port the BC7 and BC6H modes to Rust (SIMD), compare error and speed per mode
- vorbis_rs 0.5 (aoTuV libvorbis, libogg) | C | `regia_asset_pipeline`, feature `audio_transcode` (the Ogg Vorbis cook transcode) | no Rust Vorbis encoder exists | pre-existing (ADR-1593/1602); ADR-3230; a Rust Vorbis encoder, or a cook to Opus through the Rust codec
- mlua 0.12 (Lua 5.1.5, built by lua-src) | C | `regia_script_lua` | the Lua scripting runtime | pre-existing (ADR-1593/1602); ADR-1751; a Rust Lua VM only if one reaches Lua 5.1 compatibility and speed
- oidn 2.5 (Intel Open Image Denoise, native library) | C++ | `regia_pt`, feature `denoise` (path-tracer reference images, tools only) | the reference offline denoiser | pre-existing (ADR-1593/1602); a Rust or WGSL denoiser for reference renders, or keep as a tool
- openxr 0.22 (dynamically loaded OpenXR loader) | C (loader) | `regia_xr`, feature `openxr-loader` (not on Android) | the standard way to reach an OpenXR runtime | pre-existing (ADR-1593/1602); ADR-10428; the loader is the platform contract, likely kept by its own ADR
- steamworks 0.13 (Steamworks SDK) | C++ (vendor SDK) | `regia_steam`, feature `steamworks` (desktop only); the networking sample's `steamworks` feature | the only client for Steam services | pre-existing (ADR-1593/1602); a vendor SDK, kept by its own ADR
- tracy-client 0.19 / tracy-client-sys 0.30 (Tracy client) | C++ | `regia_core`, feature `tracy` (through tracing-tracy 0.12) | streams the engine's `tracing` spans to the Tracy profiler | pre-existing (ADR-1593/1602); a Rust client for the Tracy protocol, or the engine's own trace capture
- regia_dlss (NVIDIA NGX, DLSS Super Resolution) | C shim and vendor SDK | `regia_dlss`, built only when the SDK is present | the only way to run DLSS | pre-existing (ADR-1593/1602); ADR-2002; a vendor SDK, kept by its own ADR
- regia_xess (Intel XeSS runtime library) | C (vendor library, loaded at run time) | `regia_xess`, when the SDK is generated | the only way to run XeSS | pre-existing (ADR-1593/1602); ADR-4656; a vendor library, kept by its own ADR
- rav1d (dav1d translated to Rust) | Rust translated from C, largely `unsafe` | `regia_media` (AV1 decode) | an AV1 decoder at dav1d speed with a safe API | pre-existing (ADR-1593/1602); ADR-1593, ADR-1869; a bulk translation, review as unsafe-Rust debt, not FFI
- unsafe-libopus 0.2 (libopus 1.3.1 translated to Rust) | Rust translated from C, `unsafe` | `regia_media` (`opus`, `voice_opus`, `encode::opus`) | the Opus codec for media and voice | pre-existing (ADR-1593/1602); ADR-1593, ADR-1911; a safe Rust Opus decoder and encoder, tested against this crate
- ring 0.17 | C and assembly (cryptographic primitives) | through rustls and quinn in `regia_net`, `regia_asset` and the release-chunk tooling | the TLS and QUIC stack's crypto provider | pre-existing (ADR-1593/1602); swap the rustls provider for a Rust one when one is audited and fast enough
- blake3 1.8 | Rust with C and assembly SIMD kernels | content hashing across the workspace (assets, caches, packs), including the deterministic crates `regia_world_geom` (cooked-data integrity hashes) and `regia_voxel_core` (`VoxelField::field_hash`) (exempt under ADR-14637 item 3: the output is fixed by the BLAKE3 specification) | the fastest content hash; the Rust portable path stays as the reference | pre-existing (ADR-1593/1602); build with the `pure` feature and compare throughput
- libfuzzer-sys (libFuzzer) | C++ | the fuzz targets only, never shipped | the fuzzing engine of `cargo fuzz` | pre-existing (ADR-1593/1602); test tooling, likely kept
- Tracy profiler GUI | C++ (BSD-3-Clause), external tool | launched from the editor and connected to a running game; never linked into an engine binary | the alpha deep profiler (ADR-14637 item 8) | new under ADR-14637; the editor's own profiler views replace it after the alpha
- winit 0.30.13 | Rust (Apache-2.0), vendored | windowing for the editor, the player and `egui-winit` | the 0.30.13 bug fixes in `vendor/winit/REGIA-PATCHES.md` (ADR-15354) | not a rewrite: already Rust; drop a patch row when upstream 0.30 carries that fix |
- Heightfield cave carve | Rust | regia_phys_core::tools::cave_carve | Reuse existing engine-general bake routines with caller thresholds, grid triangle enumeration and quantization | Keep the Rust implementation; revisit bake cost and scratch allocation after alpha.
- Axis-spring hover | Rust | `regia_phys_core::hover` | Reuse existing observed-motion primitives and integrator | Retain deterministic operation order and replace only behind the typed law seam.
- `regia_phys_core::character::seat` | Rust | hierarchy carry, seat offsets and upright basis | reuse existing transform helpers | retain the Rust implementation and differential oracle
- Swash surf synth and ring pool | TypeScript | `regia_audio::surf` (ADR-16501) | a working synthesized surf, damped-sinusoid pool and trade-wind bed | the Rust port in `crates/regia_audio/src/surf` is the rewrite; the TypeScript is the cited source and is not a runtime dependency
- swash foam/ocean filter | WGSL rewritten in Rust | regia_terrain ocean foam look | beach water look | already Rust
- botanic-gen ISC | JavaScript and GLSL | plant export crown light, bough cards and the foliage leaf shader | port of the surveyed plant light | rewrite landed in Rust and WGSL
- Wicked Engine wetmap (commit d801e9eab2) | HLSL, rewritten | `regia_terrain::wave_wet` and `gpu/wave_wet.wgsl` | wetness memory that follows moving water and dries on a slope | already rewritten in Rust and WGSL (ADR-16544); no HLSL remains
- Wicked Engine mesh blend (commit d801e9eab2) | HLSL rewritten to Rust and WGSL | `regia_render` screen-space mesh blend (`mesh_blend.rs`, `shaders/mesh_blend.wgsl`, `frame/mesh_blend_pass.rs`) | the published prepare, expand and resolve passes; no smaller crate matches that seam blend | already rewritten in Rust and WGSL (ADR-16524); no HLSL is linked or compiled
- Wicked Engine water ripples (commit d801e9eab2) | Rust/WGSL (rewrite of C++/HLSL, no foreign code left) | regia_terrain water contact ripples | MIT port rewritten in Rust and WGSL at intake | already rewritten; no FFI and no HLSL remain (ADR-16548)
- swash sand law | TypeScript/WGSL | regia_terrain sand slump | repose/Culmann/slide | Rust rewrite of the slump kernel (deterministic sim, no FFI).
