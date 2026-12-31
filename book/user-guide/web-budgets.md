# Browser build budgets

<!-- index: Web budgets -->
<!-- index: Browser limits -->

The limits a browser build has to stay inside, and what the engine does when it does not. Two kinds of build run in a
browser, and their limits differ:

- a **browser game**, built with `regia package web` ([Web games](../agents/web-games.md));
- the **product viewer**, built with `regia viewer pack` ([Web player](../agents/web-player.md)).

**What works today.** `regia package web` refuses a project that has an `assets/` or `content/` folder
(`web_assets_unsupported`), and the browser game host does not draw a scene yet. The package budgets and the product
viewer's limits below apply now. The texture, mesh and tier limits of browser games are those of engine code that is
tested but not yet connected to a packaged game: author to them, but do not expect a build to check them. Web virtual
geometry is a proposal with no code.

Each number is followed, in this page's source, by a comment that names the file and line it comes from. A test
compares the numbers with the code.

## Texture formats and fallbacks

Browser games ship KTX2 textures, precompressed in several formats, because no one compressed format works on every
device. The web texture cook writes three variants of each texture by default: BC, ETC2/EAC and ASTC. An uncompressed
RGBA8 variant is an option of the cook.

| Format family | Accepted | Refused |
|---|---|---|
| BC (desktop GPUs) | BC1, BC3, BC4, BC5, BC7 | BC2, BC6H, signed variants |
| ETC2/EAC (phones) | RGB8, RGB8A1, RGBA8, R11, RG11 | signed variants |
| ASTC (phones, some laptops) | LDR, every two-dimensional block size | HDR |
| Uncompressed | RGBA8, RG8 | floating-point formats |
| Basis Universal (ETC1S, UASTC) | none: this build has no transcoder | all, with `web_basis_unavailable` |

The browser build picks one variant from what the GPU device reports, never from the browser's name:

1. The first variant that the device samples directly, in the order the cook wrote them.
2. If there is none, a variant that the CPU can decode. It becomes RGBA8, or RG8 for a two-channel normal map when the
   device supports that. This costs load time and far more GPU memory than the compressed form.
3. If the choice does not fit the memory given to that texture, the largest mips are dropped until it does.
4. If nothing fits even at the smallest mip, the texture is refused with `web_texture_over_budget`. If no variant is
   usable, it is refused with `web_texture_unsupported`. Both happen before any GPU memory is allocated.

Normal and data maps must be linear. An sRGB variant of one is skipped, because decoding it as color would change its
meaning.

The product viewer does not use these variants. `regia viewer pack` writes color maps as JPEG and other maps as PNG,
and copies a KTX2 file through unchanged.

## Texture sizes

The device sets the size limit. These are the sizes every device of each browser API supports:

<!-- webgl2_floor() returns the WebGL2 limits of wgpu-types 30.0.1, src/limits.rs:560. -->
<!-- webgpu_baseline() returns the default WebGPU limits of wgpu-types 30.0.1, src/limits.rs:424. -->

| | WebGL2 | WebGPU |
|---|---|---|
| 2D texture side | 2,048<!-- limit: texture_2d_webgl2 crates/regia_render/src/web_game/plan.rs:235 webgl2_floor --> | 8,192<!-- limit: texture_2d_webgpu crates/regia_render/src/web_game/plan.rs:249 webgpu_baseline --> |
| 3D texture side | 256<!-- limit: texture_3d_webgl2 crates/regia_render/src/web_game/plan.rs:235 webgl2_floor --> | 2,048<!-- limit: texture_3d_webgpu crates/regia_render/src/web_game/plan.rs:249 webgpu_baseline --> |
| Array layers | 256<!-- limit: texture_layers crates/regia_render/src/web_game/plan.rs:235 webgl2_floor --> | 256<!-- limit: texture_layers crates/regia_render/src/web_game/plan.rs:235 webgl2_floor --> |

Many devices support more, but a texture above the WebGL2 column does not load on every device that can open the page.
**Keep browser textures within the WebGL2 column.** The web cook and the variant choice above do not check the side
length, so an oversized texture is first noticed when the GPU device refuses to create it.

The web loader does not accept 3D textures in KTX2 files. Compressed variants need both sides to be at least one
compression block long; a smaller texture is refused when it is cooked.

In the product viewer, `regia viewer pack` scales a texture down so that its longer side is at most
512<!-- limit: viewer_texture crates/regia_viewer_pack/src/cook.rs:56 max_texture_px --> pixels (a KTX2 file is not scaled), and the player draws to a canvas of at most 2,048<!-- limit: viewer_canvas crates/regia_web/src/options.rs:129 MAX_DRAWING_SIDE -->
pixels a side. A larger canvas is drawn at that size and stretched, keeping its shape.

## Meshes and triangles

There is no triangle budget for browser games: nothing in the engine counts triangles and refuses a scene. What limits
a mesh is the size of one GPU buffer: 256 MiB<!-- limit: buffer_size crates/regia_render/src/web_game/plan.rs:235 webgl2_floor --> is the most that every device supports. For the vertex and index
layouts of the Low tier, that gives:

| | Limit |
|---|---|
| Size of one vertex | 56 bytes<!-- limit: vertex_stride crates/regia_render/src/web_game/pipelines.rs:41 LOW_VERTEX_STRIDE --> |
| Extra size of one skinned vertex | 32 bytes<!-- limit: skin_stride crates/regia_render/src/web_game/pipelines.rs:46 LOW_SKIN_STRIDE --> |
| Size of one instance | 64 bytes<!-- limit: instance_stride crates/regia_render/src/web_game/pipelines.rs:44 LOW_INSTANCE_STRIDE --> |
| Vertices in one vertex buffer | 4,793,490<!-- limit: vertices_per_buffer crates/regia_render/src/web_game/pipelines.rs:41 LOW_VERTEX_STRIDE --> |
| Triangles in one buffer of 32-bit indices | 22,369,621<!-- limit: triangles_per_buffer crates/regia_render/src/web_game/plan.rs:235 webgl2_floor --> |

These are ceilings of the API, not targets. A mesh near them uses most of a device's memory on its own, so the
download and memory budgets below run out first.

The render tier sets the other scene limits:

| | Low | Standard | High |
|---|---|---|---|
| Runs on | WebGL2 | WebGPU | WebGPU, only when the game asks for it |
| Lights | 16<!-- limit: lights_low crates/regia_render/src/web_game/plan.rs:107 MAX_LOW_LIGHTS --> | 64<!-- limit: lights_standard crates/regia_render/src/web_game/plan.rs:108 max_lights --> | 256<!-- limit: lights_high crates/regia_render/src/web_game/plan.rs:109 max_lights --> |

**Plan for the Low tier.** The browser start-up code asks the device for WebGL2 limits on WebGPU too, except for texture
sizes, so the storage buffers and compute that the higher tiers need are not available yet. A WebGPU device is still
assigned to the Standard tier.

On the Low tier, a skinned draw reads at most 64<!-- limit: joints crates/regia_render/src/web_game/mod.rs:129 MAX_LOW_JOINTS --> joints, and the sun has 2<!-- limit: shadow_cascades_low crates/regia_render/src/web_game/mod.rs:135 LOW_SHADOW_CASCADES --> shadow
cascades. A skin with more joints is split into several draws. If one triangle alone needs more joints than a draw can
hold, the mesh is refused with `skin_palette_triangle_too_wide`.

The product viewer does have mesh limits. A package beyond one of them is refused with `pack_bad_mesh`:

| Product viewer | Limit |
|---|---|
| Meshes | 4,096<!-- limit: viewer_meshes crates/regia_viewer_pack/src/mesh.rs:43 MAX_MESHES --> |
| Vertices | 4,194,304<!-- limit: viewer_vertices crates/regia_viewer_pack/src/mesh.rs:45 MAX_VERTICES --> |
| Triangles | 4,194,304<!-- limit: viewer_triangles crates/regia_viewer_pack/src/mesh.rs:47 MAX_INDICES --> |
| Morph targets | 64<!-- limit: viewer_morphs crates/regia_viewer_pack/src/mesh.rs:49 MAX_MORPH_TARGETS --> |

## Web virtual geometry (proposed, not built)

No browser tier draws cluster geometry. The visibility-buffer pass is reported as `not_on_web`, and its fallback is
ordinary meshes with authored levels of detail, so **ship levels of detail for browser games**. The values in this
section are from a proposed specification. Nothing enforces them, they are not measured, and they can change.

The cluster size is the one the native renderer uses today: at most 64<!-- limit: cluster_vertices crates/regia_render/src/visbuffer/meshlet.rs:27 MAX_MESHLET_VERTICES --> vertices and
124<!-- limit: cluster_triangles crates/regia_render/src/visbuffer/meshlet.rs:29 MAX_MESHLET_TRIANGLES --> triangles in a cluster.

| Proposed limit | Laptop | Phone |
|---|---|---|
| Decoded size of one page of clusters | 64 KiB<!-- limit: webvg_page docs/specs/147-web-virtual-geometry.md:133 decoded_bytes --> | 64 KiB<!-- limit: webvg_page docs/specs/147-web-virtual-geometry.md:133 decoded_bytes --> |
| Memory slot that pages are stored in | 4 KiB<!-- limit: webvg_slot docs/specs/147-web-virtual-geometry.md:231 slot_count --> | 4 KiB<!-- limit: webvg_slot docs/specs/147-web-virtual-geometry.md:231 slot_count --> |
| GPU memory for pages | 32 MiB<!-- limit: webvg_arena_laptop docs/specs/147-web-virtual-geometry.md:243 slots --> | 16 MiB<!-- limit: webvg_arena_phone docs/specs/147-web-virtual-geometry.md:244 slots --> |
| Largest single download request | 1 MiB<!-- limit: webvg_span docs/specs/147-web-virtual-geometry.md:219 1048576 --> | 1 MiB<!-- limit: webvg_span docs/specs/147-web-virtual-geometry.md:219 1048576 --> |
| Geometry downloaded for the first view, target | 8 MiB<!-- limit: webvg_first_laptop docs/specs/147-web-virtual-geometry.md:381 8388608 --> | 6 MiB<!-- limit: webvg_first_phone docs/specs/147-web-virtual-geometry.md:381 6291456 --> |
| Geometry downloaded for the first view, hard limit | 24 MiB<!-- limit: webvg_first_hard docs/specs/147-web-virtual-geometry.md:381 25165824 --> | 24 MiB<!-- limit: webvg_first_hard docs/specs/147-web-virtual-geometry.md:381 25165824 --> |

A single cluster larger than a page gets a page of its own. The proposed behavior when a limit is broken:

- A device with fewer than 8<!-- limit: webvg_storage_buffers docs/specs/147-web-virtual-geometry.md:303 SinglePassFallback::StorageLimits --> storage buffers per shader stage, which includes every WebGL2
  device, does not run this path (`webvg_limits`) and draws ordinary meshes.
- When the page memory is full, pages that are not needed are evicted. If the pages in use still do not fit
  (`webvg_arena_exhausted`), the renderer draws a coarser version and tries again.
- A server that ignores range requests is reported as `webvg_range_denied`.
- A page that is not cross-origin isolated decodes one page of clusters at a time. That is slower but not an error
  (`webvg_isolation_unavailable`).

## Memory and downloads

`regia package web` measures the finished package against these budgets. Downloads count the bytes sent, so a
compressed file counts at its compressed size:

| Browser game package | Target | Hard limit | `[web.budgets]` key |
|---|---|---|---|
| Start-up download: page, scripts and WebAssembly module | 8 MiB<!-- limit: wasm_target crates/regia_cli/src/web_package.rs:317 StartupWasm --> | 16 MiB<!-- limit: wasm_hard crates/regia_cli/src/web_package.rs:317 StartupWasm --> | `startup_wasm_mib` |
| Start-up script alone, uncompressed | 4 KiB<!-- limit: bootstrap_target crates/regia_cli/src/web_package.rs:318 Bootstrap --> | 8 KiB<!-- limit: bootstrap_hard crates/regia_cli/src/web_package.rs:318 Bootstrap --> | none |
| Download until the game is playable | 24 MiB<!-- limit: first_target crates/regia_cli/src/web_package.rs:319 FirstPlayable --> | 32 MiB<!-- limit: first_hard crates/regia_cli/src/web_package.rs:319 FirstPlayable --> | `first_playable_mib` |
| Complete download | 96 MiB<!-- limit: content_target crates/regia_cli/src/web_package.rs:320 CompleteContent --> | 128 MiB<!-- limit: content_hard crates/regia_cli/src/web_package.rs:320 CompleteContent --> | `complete_content_mib` |
| WebAssembly memory at start | 64 MiB<!-- limit: initial_target crates/regia_cli/src/web_package.rs:321 InitialMemory --> | 128 MiB<!-- limit: initial_hard crates/regia_cli/src/web_package.rs:321 InitialMemory --> | `initial_memory_mib` |
| WebAssembly memory, maximum | 512 MiB<!-- limit: maximum_target crates/regia_cli/src/web_package.rs:322 MaximumMemory --> | 512 MiB<!-- limit: maximum_hard crates/regia_cli/src/web_package.rs:322 MaximumMemory --> | `maximum_memory_mib` |

Over a target, the build succeeds and the size report says `over target`. Over a hard limit, the build fails with
`web_budget_exceeded`, which lists every budget that is over, and an existing package is left as it was. To raise a
limit, set its key in `Regia.toml` ([Budgets](../agents/web-games.md#budgets)). WebAssembly memory cannot grow past the
maximum the module was built with; an allocation beyond it fails in the running game.

GPU memory is separate from WebAssembly memory. Each render tier has a planned total for textures, meshes and render
targets:

| | Low | Standard | High |
|---|---|---|---|
| GPU memory | 256 MiB<!-- limit: residency_low crates/regia_render/src/web_game/plan.rs:76 residency_budget_bytes --> | 384 MiB<!-- limit: residency_standard crates/regia_render/src/web_game/plan.rs:77 residency_budget_bytes --> | 512 MiB<!-- limit: residency_high crates/regia_render/src/web_game/plan.rs:78 residency_budget_bytes --> |

The engine reports this total in the renderer's status but **does not enforce it**. A game that goes over gets no
message from the engine; the browser may run out of memory and lose the GPU device.

On the Low tier, one uniform buffer binding holds at most 16 KiB<!-- limit: uniform_binding_webgl2 crates/regia_render/src/web_game/plan.rs:235 webgl2_floor -->.

Browser content is downloaded in chunks of 256 KiB<!-- limit: chunk_default crates/regia_asset/src/web/chunk_index.rs:14 WEB_CHUNK_SIZE_DEFAULT --> by default. A chunk size below 4 KiB<!-- limit: chunk_min crates/regia_asset/src/web/chunk_index.rs:16 WEB_CHUNK_SIZE_MIN --> or above
8 MiB<!-- limit: chunk_max crates/regia_asset/src/web/chunk_index.rs:18 WEB_CHUNK_SIZE_MAX --> is refused (`web_plan_invalid`). The loader has at most 4<!-- limit: in_flight crates/regia_asset/src/web/loader.rs:17 WEB_MAX_IN_FLIGHT_DEFAULT --> requests running at once by
default, and stops a response that is larger than it should be (`web_response_too_large`).

The product viewer has two sets of size limits. The package reader refuses a package beyond the first set:

| Product viewer package | Refused above |
|---|---|
| One file | 64 MiB<!-- limit: viewer_file_bytes crates/regia_viewer_pack/src/lib.rs:60 MAX_FILE_BYTES --> |
| All files together | 256 MiB<!-- limit: viewer_package_bytes crates/regia_viewer_pack/src/lib.rs:62 MAX_PACKAGE_BYTES --> |
| Number of files | 512<!-- limit: viewer_files crates/regia_viewer_pack/src/lib.rs:64 MAX_FILES --> |

The second set is the download budget. `regia viewer pack` prints a warning above it, and fails only with
`--strict-budget`:

| Product viewer download | Budget |
|---|---|
| Whole package | 3,000,000 bytes<!-- limit: viewer_budget crates/regia_viewer_pack/src/lib.rs:67 BUDGET_BYTES --> |
| Mesh file | 2,000,000 bytes<!-- limit: viewer_mesh_budget crates/regia_viewer_pack/src/lib.rs:69 MESH_BUDGET_BYTES --> |
| JSON files | 600,000 bytes<!-- limit: viewer_json_budget crates/regia_viewer_pack/src/lib.rs:72 JSON_BUDGET_BYTES --> |

## What happens when a limit is broken

| Limit | Result | Code |
|---|---|---|
| Package over a hard limit | The build fails | `web_budget_exceeded` |
| Package over a target | The build succeeds; the size report says so | none |
| Budget override that is zero, too large or misspelled | The build fails | `web_config_invalid` |
| Project with source assets | The build fails | `web_assets_unsupported` |
| WebGPU device below what WebGL2 guarantees | WebGL2 is tried next | none |
| WebGL2 device below what WebGL2 guarantees | The renderer does not start | `web_below_webgl2_floor` |
| Neither WebGPU nor WebGL2 usable | The renderer does not start | `web_no_gpu` |
| Texture with no usable variant | The texture is refused | `web_texture_unsupported` |
| Texture that ships only as Basis | The texture is refused | `web_basis_unavailable` |
| Texture over its memory budget | Largest mips dropped, then refused | `web_texture_over_budget` |
| Texture side over the device limit | The GPU device refuses it | a GPU validation error |
| Canvas over the device limit (browser game) | The frame is not drawn | `web_frame_failed` |
| Skin with too many joints | Split into several draws, or refused for one triangle | `skin_palette_triangle_too_wide` |
| GPU memory over the tier's total | Not checked | none |
| Triangle count (browser game) | Not checked | none |
| Viewer mesh over a count limit | The package is refused | `pack_bad_mesh` |
| Viewer package over a size limit | The package is refused | `pack_too_large` |
| Viewer package over its download budget | A warning, or an error with `--strict-budget` | none |

In the browser, the product viewer's player reports both `pack_bad_mesh` and `pack_too_large` as `package_invalid`.
