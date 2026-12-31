# 147 — Web virtual geometry

Status: proposed (ADR-15788). The experimental implementation includes the
page codec, range scheduler, visibility passes and same-run quality checks.
ADR-16978 describes the current browser limits. The player can request a
core device and report its status. It still uses the viewer to draw, pending
a browser range source and a resolve that fits the core storage limits.

The alpha demo runs on the two partner-game websites and on regiaengine.com. Work
that is not ready at the v0.9.7 cut stays behind an experimental switch, default
off, or moves to a later version. It does not block the alpha. Site pages are a
website task. They deploy only when that release says so.

## 1. What already exists

Do not rebuild these. Do not bump `MESHLET_FORMAT_VERSION`. Do not change the
`.fmlt` bytes.

| Piece | Where | What the web path must keep |
|---|---|---|
| Meshlet DAG | `crates/regia_asset_pipeline/src/meshlet.rs` | Level 0 uses `meshopt::build_meshlets` with 64 vertices and 124 triangles. Groups are about 8 (`MeshletSettings::group_size`). Simplification locks the group border. Parent spheres enclose every member. `builds_a_dag_whose_levels_shrink_to_few_roots` asserts `parent_error >= lod_error` and that the parent sphere encloses the child sphere. |
| Cluster record | `crates/regia_render/src/visbuffer/meshlet.rs` | Magic `FMLT`, `MESHLET_FORMAT_VERSION = 1`, `MESHLET_TYPE_PATH = "regia_render::MeshletMesh"`, `MAX_MESHLET_VERTICES = 64`, `MAX_MESHLET_TRIANGLES = 124`, `ROOT_ERROR = f32::MAX`. `Meshlet` is 96 bytes: bounds, normal cone (axis xyz, cutoff w; a cutoff of 1 or more never culls), lod sphere, parent sphere, `lod_error`, `parent_error`, vertex and triangle ranges, level. The LOD cut draws a cluster whose own projected error is inside the threshold and whose parent's is not. Siblings share spheres, so a group switches together. |
| Visibility pass | `crates/regia_render/src/visbuffer/mod.rs` | Opt-in. Cull (frustum, LOD cut, normal cone, two-phase Hi-Z: last-frame-visible clusters first, pyramid from that depth, then the rest), `R32Uint` visibility ids, material resolve through `lab_forward.wgsl` with `VISBUFFER`. Cluster memory is the arena in ADR-353. That arena stays. The 4 KB page arena in § 4 is a second buffer for streamed pages on the web path. |
| Residency | `crates/regia_render/src/visbuffer/residency.rs` | ADR-3118. Bands by the `parent_error` ladder. The base band stays resident. Finer bands load under a byte budget with LRU eviction. An absent cluster stores `lod_error = f32::MAX`. A resident cut cluster stores `lod_error = 0`, so only the parent test decides. Scheduling is `visbuffer/gpu/resident.rs`. |
| Software raster | `crates/regia_render/src/visbuffer/software.rs`, `vis_software.wgsl`, `vis_software_merge.wgsl` | ADR-1887. `MAX_SOFTWARE_PX = 64`. Two 32-bit atomics per pixel (depth, then id). The cull routes through `takes_software` in `vis_cull.wgsl`. Two cull phases live in `visbuffer/gpu.rs` (`cull_phase1`, `cull_phase2`). |
| Resolve limits | `visbuffer/gpu.rs` `RESOLVE_STORAGE_BUFFERS = 11`; `visbuffer/single_pass.rs` `SinglePassFallback::StorageLimits` | The native resolve bind group does not fit a WebGPU stage whose storage-buffer limit is 8. The web path splits the group or takes this fallback. It does not raise the native constant. |
| GTAO | `crates/regia_render/src/ssao.rs`, `shaders/ssao.wgsl`, `SsaoMode::GtaoHalfRes`, `SsaoMode::GtaoFull` | ADR-3202. Keep it. Do not port another horizon-based occlusion technique. |
| Product viewer | `crates/regia_web/src/browser/gpu.rs`, `crates/regia_web/src/scene.rs`, `crates/regia_viewer/src/gpu.rs` | Today's web player. See § 5. |
| Browser game host | `crates/regia_web_game/src/lib.rs`, `crates/regia_web_game/src/host.rs` | ECS, tasks and seams. The host's own text says the renderer is not part of this host yet. Spec 141 § 3 keeps cluster visibility off the browser baseline. This spec adds an opt-in path. It does not change spec 141's wasm or first-playable budgets, and it does not change spec 42. |

Public papers already behind the DAG and GTAO stay as recorded in `docs/provenance.md`. This spec does not re-port meshoptimizer or the GTAO kernel.

## 2. Reference

The page codec and the 3D Hilbert function follow the Apache-2.0 repository
`webgpu-virtual-mesh` at commit `563e2b04bdfeeb52ebbcc7da6d061f2a433a4167`
(`https://github.com/ericflo/webgpu-virtual-mesh`). The pinned `LICENSE` is the
Apache-2.0 text. Its appendix copyright line is the unfilled boilerplate. Source
files in that tree carry no separate copyright header.

Numbers published with that tree (frame rate, SSIM, PSNR, bytes on the wire) come
from one Radeon 8060S. They are claims. They are not the acceptance bars in § 6
and they are not Regia measurements.

The Regia container in § 3 is not that tree's `VMT3`, `VGS1`, `VMS1` or `WMT1`
layout. A page's codec blob is the input the ported decoder accepts. Copying
those bytes into the Regia repo is the page-codec lane's job, under § 8.

## 3. Cooked pack `webvg-pack`

Registry name `webvg-pack`. File pattern `<id>.vgpack`. Kind: cooked. Magic
`VGPK`. Version 1. Little-endian. Registered in `docs/formats/format-hashes.ron`,
with the frozen v1 example in the format corpus.

`.fmlt` remains the runtime cluster DAG the native visibility path loads. The
pack is a streaming encoding of the same `Meshlet` records (96 bytes, same
fields). A cook that emits a pack also emits `.fmlt` as it does today.

### 3.1 Header (128 bytes)

| Offset | Type | Field |
|---|---|---|
| 0 | 4 bytes | `VGPK` |
| 4 | u32 | `version`. v1 stores 1. |
| 8 | u32 | `flags`. Bit 0 must be 1: the directory is in the streaming order of § 4.1. Other bits 0. |
| 12 | u32 | `page_count`, at least 1. |
| 16 | u32 | `cluster_count`, at least 1. |
| 20 | u32 | `source_vertex_count` |
| 24 | u32 | `source_index_count` |
| 28 | u32 | `lod_band_count`, at least 1. |
| 32 | u32 | `hilbert_order`. v1 stores 8. |
| 36 | u32 | `first_view_pages`, in `1..=page_count`. The leading directory entries are the coarse cut the demo fetches before the first drawn frame. |
| 40 | 4 × f32 | Object-space bounding sphere, center xyz and radius w. |
| 56 | u64 | `directory_offset`. v1 stores 128. |
| 64 | u64 | `payload_offset`. Multiple of 4, and at least `128 + 48 * page_count`. |
| 72 | 32 bytes | BLAKE3-256 of every byte from offset 128 through EOF. The hash does not cover the header. |
| 104 | 24 bytes | Zeros. |

A truncated file, a bad magic, a non-zero reserved byte, `hilbert_order` other
than 8, `flags` other than 1, or a hash mismatch is `webvg_pack_unsupported_version`
when `version` is 0 or the header is not a v1 header, `webvg_pack_hash` when the
only fault is the BLAKE3, and `webvg_pack_newer_version` when `version` is greater
than 1. A v1 file that fails a v1 rule uses `webvg_pack_unsupported_version`.
Loaders do not skip trailing bytes and do not guess.

### 3.2 Directory entry (48 bytes, `page_count` of them)

Packed at `directory_offset`, no gap between entries.

| Offset | Type | Field |
|---|---|---|
| 0 | u32 | `page_id`. No other entry has the same id. The streaming order is the directory order, not id order. |
| 4 | u32 | `lod_band`. 0 is the finest band. Equal to the maximum `Meshlet.level` of the clusters in the page. |
| 8 | u64 | `hilbert_rank`. § 4.1. Root pages store 0. |
| 16 | u32 | `flags`. Bit 0 = root page (every cluster has `parent_error == ROOT_ERROR`). Other bits 0. |
| 20 | u32 | `payload_length`, including the 32-byte page header. At least 32. |
| 24 | u32 | `decoded_bytes`. The reconstructed cluster bytes before the arena rounds them up. At least 96. |
| 28 | u32 | `cluster_begin`. Index of this page's first cluster in the mesh's cluster list. |
| 32 | u32 | `cluster_count`, at least 1. The page's range does not overlap another page. The ranges cover `0..cluster_count` from the file header. |
| 36 | u32 | Reserved 0. |
| 40 | u64 | `payload_file_offset`. Absolute, multiple of 4, inside the file, and `payload_file_offset + payload_length` does not pass EOF. |

Pages are stored in directory order. Padding between payloads is 0, 1, 2 or 3
zero bytes so the next payload starts on a 4-byte boundary. `payload_offset`
points at the first payload.

### 3.3 Page payload

| Offset | Type | Field |
|---|---|---|
| 0 | 4 bytes | `VGPG` |
| 4 | u32 | `version` = 1 |
| 8 | u32 | `flags`. Bit 0 matches the directory root bit. |
| 12 | u32 | `cluster_count`. Matches the directory. |
| 16 | u32 | `triangle_count` |
| 20 | u32 | `decoded_bytes`. Matches the directory. |
| 24 | u32 | `codec_bytes`. Length of the blob that follows. |
| 28 | u32 | Reserved 0. |
| 32 | `codec_bytes` | Codec blob. |

The v1 codec blob begins with the u32 little-endian magic `0x385A4D56` (ASCII
`VMZ8`). The rest is the page the function `vmz8DecodeEdgebreaker` and the VMZ8
page decode in `src/engine/meshlet-decoder.ts` of the pinned reference accept.
A short blob is `webvg_page_truncated`. A bad magic, a symbol outside 0..=5, or
a decode that does not consume the blob exactly is `webvg_page_symbol`.

Decoded output is the existing `Meshlet` records plus the vertex-index list and
the triangle list those records already point at. Positions are f32. A round
trip compares triangle indices for equality and positions with `f32::to_bits`.
The quantizer is the reference page quantizer, ported, not a second grid.

One page holds clusters of a single `lod_band`. The cook packs clusters that
share a Hilbert cell, splitting so `decoded_bytes` stays at most 65536. A single
cluster that is already larger is its own page and may pass 65536. Two clusters
may not share a page that passes 65536.

### 3.4 Version rule (spec 12 § 4a)

v1 is the first version. There is no v0 layout to migrate. `regia upgrade-project`
lists `webvg-pack`, checks that the version is 1, and rewrites nothing. Version 0
and any version other than 1 are refused with the codes in § 3.1. A later shape
change bumps the version, ships a migrator, keeps the old fixture, and updates
`upgrade-project` in the same change. The codec lane adds fuzz target
`webvg-pack` and the corpus file
`crates/regia_agent/tests/fixtures/format-corpus/webvg-pack/v1.vgpack`. This spec
does not add the target. The maintainers run `cargo xtask check-formats --update` after
the format is registered. Do not edit `format-hashes.ron` by hand in the spec lane.

### 3.5 Where the code goes

Pure encode and decode live in `regia_render` (a module under `visbuffer`, no
GPU types in the pure functions). `regia_asset_pipeline` already depends on
`regia_render` and calls them from the meshlet cook. `regia_web_game` must not
depend on `regia_asset_pipeline`. No new crate. No new dependency.

### 3.6 Codec acceptance

| Id | Setup | Expect |
|---|---|---|
| C1 | Encode a triangle, a 2-triangle quad, and the bumpy grid the meshlet cooker already builds. Decode. | Triangle indices equal the source. Dequantized positions match `to_bits`. `Meshlet` bounds, cone, `lod_error`, `parent_error` and level match the `.fmlt` clusters for the same input. `parent_error >= lod_error` still holds. |
| C2 | Decode a codec blob captured from the reference decoder's input at the pinned commit (one small page the lane checks in). | Indices and dequantized positions match that decoder's output, bit for bit. If the reference tools cannot run, the contributor records the command it would have run and still ships C1. It does not invent a second blob and call it a capture. |
| C3 | Flip one payload byte. Truncate the file inside a payload. Set `version` to 0 and to 2. Corrupt the BLAKE3. | `webvg_page_symbol` or `webvg_page_truncated`, `webvg_pack_unsupported_version`, `webvg_pack_newer_version`, `webvg_pack_hash`, in that order of cases. No panic. |
| C4 | Run `upgrade-project` on a v1 pack in a temp project. | The file bytes are unchanged. A version word of 2 is refused and the file is unchanged. |
| C5 | Fuzz target `webvg-pack` on the corpus fixture. | The parser returns a structured error or a mesh. It does not panic. The target exists before the format is called frozen. |

## 4. Streaming

### 4.1 Page order

`hilbert_order` is 8: each axis has 256 cells. The mesh AABB is expanded to a
cube (minimum corner, side = the longest axis; a zero side becomes 1). A page
centroid is the center of the AABB of its clusters' bound centers. The cell is

`floor((p - origin) / side * 256)`, each axis clamped to 0..=255.

The rank is `hilbert3d(cell.x, cell.y, cell.z, 8)`, the transcription of
`hilbert3D` in `tools/pack-static.mjs` at the pinned commit (Skilling's curve,
"Programming the Hilbert curve", AIP Conf. Proc. 707, 2004; Butz, IEEE Trans.
Computers, 1971, is the earlier index formulation):

1. Copy x, y, z into `X[0..3]`. `M = 1 << (bits - 1)`.
2. For `Q = M; Q > 1; Q >>= 1`, with `P = Q - 1`, and for `i` in 0, 1, 2: if `X[i] & Q` is non-zero, `X[0] ^= P`; otherwise `t = (X[0] ^ X[i]) & P`, then `X[0] ^= t` and `X[i] ^= t`.
3. For `i` in 1, 2: `X[i] ^= X[i - 1]`.
4. `t = 0`. For `Q = M; Q > 1; Q >>= 1`: if `X[2] & Q` is non-zero, `t ^= Q - 1`. Then `X[i] ^= t` for `i` in 0, 1, 2.
5. `idx = 0`. For `b` from `bits - 1` down to 0: `idx = (idx << 3) | ((X[0] >> b) & 1) << 2 | ((X[1] >> b) & 1) << 1 | ((X[2] >> b) & 1)`.

`bits` of 0 is refused. The function is pure. Streaming order of the directory:

1. Root pages (`flags` bit 0), ascending `page_id`.
2. Other pages: `lod_band` descending (coarse first), then `hilbert_rank` ascending, then `page_id` ascending.

A prefix of the file through `first_view_pages` is a drawable coarse cut: it
includes every root page.

| Id | Setup | Expect |
|---|---|---|
| S1 | `hilbert3d` at `bits = 1` for all 8 cells. | `(0,0,0)=0`, `(0,0,1)=1`, `(0,1,1)=2`, `(0,1,0)=3`, `(1,1,0)=4`, `(1,1,1)=5`, `(1,0,1)=6`, `(1,0,0)=7`. |
| S2 | `hilbert3d(0,0,0, bits)` for bits 1, 2 and 8, and `hilbert3d(1,0,0, 2)`. | 0, 0, 0, and 3. |
| S3 | Three pages: a root, a fine page and a coarse page, with centroids that land in different cells. | Directory order is root, then the coarse page, then the fine page. Re-running the cook on the same vertices yields the same bytes. |

### 4.2 HTTP Range

Static files. The client sends `Range: bytes=start-end` (RFC 9110, inclusive).
A success is status 206 and `Content-Range: bytes start-end/total` with a body
of length `end - start + 1`. A 200 that returns the whole pack, when the request
asked for a range, is `webvg_range_denied`. The client does not then use that
body as a substitute (spec 141 § 2.3). Tests use an in-memory byte source that
implements those two responses. No live network and no Cloudflare account in CI.

Cloudflare Workers static assets are the intended host for the demo packs, with
R2 holding a pack that is too large for the asset binding. The client only sees
an HTTPS URL that honors Range. The response that serves the page also sends
`Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`.
Do not require `credentialless`.

Coalesce rule, so a test does not depend on a measured round trip. Walk the
requested pages in file order. Merge a neighbor into the current range when
`next_start - prev_end <= 16384` and the merged inclusive span is at most
1 MiB (1048576 bytes). Otherwise start a new range. The constant replaces the
reference's adaptive 4 to 24 KB gap. Pad bytes inside a merged span are
returned and ignored.

| Id | Setup | Expect |
|---|---|---|
| S4 | Two payloads 100 bytes apart, each under 1 KiB. | One range. The body length equals the inclusive span. A source that answers 200 with the whole file surfaces `webvg_range_denied` and the decoded page count stays 0. |
| S5 | Two payloads 16385 bytes apart. | Two ranges. |
| S6 | Two payloads 100 bytes apart whose merged span would pass 1 MiB. | Two ranges. |

### 4.3 GPU page arena

A buffer of `slot_count * 4096` bytes. A page occupies
`ceil(decoded_bytes / 4096)` contiguous slots. The caller passes a `frame` u64
that starts at 0 and increases by 1. The arena does not read a clock.

Protected set: the pages of the current cut and the pages that hold their DAG
ancestors. Evict the unprotected page with the smallest `frame`, tie-break the
smallest `page_id`. Never evict a protected page. If the protected set itself
does not fit, return `webvg_arena_exhausted` and drop nothing that is protected.
The caller then coarsens the cut with the existing residency bands and retries.
A drawn cut's pages are resident. The count of drops of a page the current cut
needs is 0.

Demo defaults, not measurements: 32 MiB (8192 slots) for the mid-laptop tier,
16 MiB (4096 slots) for the phone tier.

| Id | Setup | Expect |
|---|---|---|
| S7 | Arena of 8 slots. Insert pages of 100, 4096 and 4097 decoded bytes. | Slot counts 1, 1 and 2. |
| S8 | Fill the arena. Touch page A on frame 1 and page B on frame 2. Insert a page that needs one slot, with neither A nor B protected. | B stays, A is the eviction. A second insert that needs a slot while A is protected and B is not evicts B. An insert that needs every slot while both are protected returns `webvg_arena_exhausted` and both stay. |

### 4.4 Workers and isolation

Decode of one page is a pure function of the payload bytes and the codebook
bytes, so a worker can run it. The scheduler takes an `isolated: bool` that the
browser binding sets from `crossOriginIsolated` once at startup.

When `isolated` is true, workers may share a `SharedArrayBuffer`. When it is
false, the scheduler does not construct a `SharedArrayBuffer`, does not import
a wasm module that was built for shared memory, and decodes on the calling
thread, at most one page per turn. Playback continues. The status method
reports `webvg_isolation_unavailable`. That code is a mode, not a failed frame.

Spec 141 § 2.3 already requires COOP `same-origin` and COEP `require-corp` for
the threaded artifact. This spec uses the same pair. It does not add a second
isolation policy.

| Id | Setup | Expect |
|---|---|---|
| S9 | `isolated = false`, three pages queued. | Three turns decode three pages. No shared-memory flag is set on the decoder input. The status code list contains `webvg_isolation_unavailable`. The mesh matches the isolated decode of the same bytes. |
| S10 | `isolated = true`. | A decode may span more than one page in one turn. The bytes match S9. |

## 5. WebGPU visibility path

### 5.1 Default player

`regia_web::browser::gpu::on_webgpu` requests the device with
`regia_viewer::gpu::request_viewer_device`. That asks for
`Limits::downlevel_webgl2_defaults().using_resolution(...)` and
`Features::empty()` (`crates/regia_viewer/src/gpu.rs`, `viewer_limits`).
`max_storage_buffers_per_shader_stage` on those limits is 0, so a compute
visibility pass cannot run on that device even when the browser has WebGPU.
Draws go through `regia_web::scene` and `regia_viewer::ViewerRenderer` (spec 42).
If WebGPU is refused before the canvas is taken, the same file falls back to
WebGL2.

`regia_web_game` does not draw. `host.rs` states that the renderer is not part
of this host. Later browser lanes own the forward/WebGL2 game frame. This
visibility path is opt-in on top of that, default off.

### 5.2 Device request

With both the `regia_web` feature `webvg` and `PlayerOptions.webvg` enabled,
the player checks the adapter before requesting a device. The viewer shares
the one device bound to the canvas (ADR-16978). If the adapter fails the
check, the player uses the default viewer request. If the core device request
fails, the player requests a fresh adapter for the viewer. The viewer limits
and the WebGL2 fallback order stay unchanged. Required limits are the WebGPU
core minimums the pass uses
(W3C WebGPU, `https://www.w3.org/TR/webgpu/#limits`):

| Limit | Core minimum | What fails closed |
|---|---|---|
| Storage buffers per shader stage | 8 | Below 8, including the viewer's downlevel device (0). `RESOLVE_STORAGE_BUFFERS` is 11, so the web resolve must fit in 8 or take `SinglePassFallback::StorageLimits`. |
| Storage buffer binding size | 134217728 (128 MiB) | A single binding larger than the adapter's value is refused. The arena and the geometry buffer stay under the adapter's `max_buffer_size`. |
| Buffer size | 268435456 (256 MiB) | Same. |
| Compute workgroup storage | 16384 bytes | Shaders stay inside it. |
| Compute invocations per workgroup | 256 | Shaders stay inside it. |
| 64-bit integer atomics | not in core (WGSL atomics are `atomic<i32>` and `atomic<u32>`) | The software raster stays the two 32-bit atomics in `vis_software.wgsl`. The path does not request a packed 64-bit atomic and does not fall over to a different raster because the feature is absent. "Fallback raster" in the plan means this existing 32-bit path. |
| `firstInstance` on indirect draws | allowed by the specification | This path still writes 0. A non-zero value is a portability failure on some implementations (a claim of the reference, not re-measured here). Base-instance data lives in a buffer. |
| Timestamp query, `shader-f16`, subgroups | optional | Not required. Frame-time notes in § 6 do not read a GPU timestamp. |

WebGL2 has no compute, no storage buffers and no indirect draws. The visibility
path does not run there. The frame stays on the viewer or on the forward Low
path. A missing limit reports `webvg_limits` and draws that fallback. Playback
continues. `webvg_unavailable` is only for a build that omitted the module
when the caller required a status read of it.

### 5.3 Agent surface

The two methods in `regia_agent::schema::METHODS` inspect and control the
host's `WebvgPath` resource. The browser's `stats().webvg` uses the same
status keys. See `book/agents/web-virtual-geometry.md` for examples.
The status codes use lowercase ASCII, digits and underscores.

| Code | When |
|---|---|
| `webvg_unavailable` | The module was not built and the caller asked for its status. |
| `webvg_limits` | The WebGPU device or a limit in § 5.2 is missing. Mode: the viewer path draws. |
| `webvg_isolation_unavailable` | `crossOriginIsolated` is false. Mode: § 4.4. Not a failed frame. |
| `webvg_range_denied` | The range request did not return 206 with the asked-for bytes. |
| `webvg_decode` | The worker returned bytes that are not a mesh (distinct from a bad symbol). |
| `webvg_pack_unsupported_version` | § 3.1. |
| `webvg_pack_newer_version` | Version greater than 1. |
| `webvg_pack_hash` | BLAKE3 mismatch. |
| `webvg_page_truncated` | The payload ends inside the codec blob. |
| `webvg_page_symbol` | The codec blob is not a v1 page. |
| `webvg_arena_exhausted` | The protected set does not fit. The frame falls back for that mesh. |

Methods:

- `render.get_webvg` returns `enabled`, `backend` (`webgpu`, `webgl2` or `absent`), `isolated`, `arena_bytes`, `resident_pages`, `limits_ok`, and `codes` (the mode codes above, possibly empty).
- `render.set_webvg` takes `enabled: bool`. Off is the default. Off draws the existing path and loads no pack.

| Id | Setup | Expect |
|---|---|---|
| V1 | Device limits equal to `downlevel_webgl2_defaults`. | `limits_ok` is false, `codes` contains `webvg_limits`, and the frame draws the viewer path. No visibility pipeline is created. |
| V2 | A test device with 8 storage buffers, compute, and no 64-bit atomics. | The software raster pipelines match the native two-atomic path (depth word, then id word). A shader that declares `atomic<u64>` or `atomic<i64>` is not in the web module. |
| V3 | `render.set_webvg { enabled: false }` after a pack was resident. | The next `render.get_webvg` reports `enabled: false` and `resident_pages: 0`. |
| V4 | `cargo check --target wasm32-unknown-unknown` for the crates this change added the path to. | The check passes. `regia_web_game` still does not depend on `regia_asset_pipeline`. |

## 6. Quality gate and the demo budget

Compare a virtual-geometry cut to a full LOD-0 raster of the same mesh, same
cameras, produced in that test. Do not load a blessed golden and do not write
one. Use `regia_test_utils::golden::ssim_rgba8` and `psnr_rgb8`. No `elapsed()`
assert and no sleep used as a wait. Cameras are fixed view-projection matrices.

SSIM: the mean over the scripted views is at least 0.98.

PSNR: `None` (length or pixel-size mismatch) fails the test. `f64::INFINITY`
(identical RGB) is counted as identical and left out of the mean. If every view
is identical, the PSNR bar passes. Otherwise the mean of the finite values is
at least 35 dB.

Cracks: in object space, a boundary edge of a drawn cluster that also belongs
to a neighboring cluster at another level must have both endpoints within
`max(1e-6, 1e-4 * diagonal)` of that neighbor's edge, where `diagonal` is the
mesh AABB diagonal. The count of edges that fail is 0. This is the locked-border
property the DAG already claims. A screen-space pixel count on lavapipe is
optional and is not a golden. The unit test is the geometric count.

The reference's reported SSIM 0.9921, mean PSNR about 39.80 dB, 0 cracks and
about 787 frames per second stay labeled as one-machine claims. They are not
these bars.

Demo scene: one static mesh the quality-gate local builds as a Regia fixture
(not a photogrammetry set from the reference). Tiers:

| Bar | Mid laptop | Phone | How a test sees it |
|---|---|---|---|
| First-view geometry | ≤ 8 MiB (8388608 bytes) | ≤ 6 MiB (6291456 bytes) | Byte length of the file prefix through `first_view_pages`. Hard fail above 24 MiB (25165824) on either tier. |
| Arena | 32 MiB | 16 MiB | § 4.3 defaults. |
| Time to a coarse cut | target ≤ 3 s | target ≤ 3 s | Recorded in the work report. Not a unit-test assert. |
| Frame time | target ≤ 16.7 ms at 1280×720 | target ≤ 33.3 ms | Recorded. Not a unit-test assert. No GPU timestamp required. |

These bars are proposed. They are not measurements of the engine today. They
do not replace spec 141 § 2.2 (wasm size and first-playable bytes).

| Id | Setup | Expect |
|---|---|---|
| Q1 | Same-run LOD-0 image and a cut image, 64×64, identical pixels, one view. | SSIM passes. PSNR is infinity and the finite mean is skipped. Crack count 0. |
| Q2 | A cut that moves one boundary vertex by more than the epsilon. | Crack count is at least 1 and the test fails. |
| Q3 | A pack whose `first_view_pages` prefix is 24 MiB + 1. | The budget check fails. A prefix of 8 MiB passes the laptop bar and fails the phone bar when the phone ceiling is selected. |
| Q4 | The demo fixture, scripted views, images produced in the test. | Mean SSIM ≥ 0.98, PSNR rule above, crack count 0. No file under a golden directory is read or written. |

## 7. Lane split

| Lane | Owns |
|---|---|
| `v097-webvg-page-codec` | § 3 and § 8. Encode, decode, fuzz target, format registration. |
| `v097-webvg-streaming` | § 4. Hilbert, Range client, arena, worker scheduler. Depends on the decode function. A hand-built v1 fixture that matches § 3 is enough to start. |
| `v097-webvg-web-visbuffer` | § 5, including the book page and the coverage row once the methods exist. Depends on the decode function and the arena. The viewer device request stays. |
| `v097-webvg-quality-gate` | § 6. The geometric crack counter and the image bars can run on the native visibility path before the web device exists. Web rows wait on the web-visbuffer lane. No golden bless. |

## 8. Third-party notice plan

No file from the reference is copied by the spec. Do not add a
`docs/ported-sources.toml` row yet: `cargo xtask notices --check` requires
`files_from` and `files_to` to be non-empty and `files_to` to exist. The
`planned` field is not a way around that for a `[[source]]` row.

When the page-codec or streaming work item copies a file:

1. Keep the Apache-2.0 header on the Rust file. State the repository URL, the
   commit `563e2b04bdfeeb52ebbcc7da6d061f2a433a4167`, and that the upstream
   LICENSE appendix leaves the copyright line unfilled.
2. Add one `[[source]]` row: project, URL, licence `Apache-2.0`, commit, the
   upstream paths, the destination paths. Both path lists are non-empty.
3. Leave the provenance rows from the spec lane in place. Append another row
   only if the copied set is narrower or wider than those rows.
4. Run `cargo xtask notices` so it regenerates `THIRD_PARTY_NOTICES.md`. Do not
   hand-edit that file.
5. If the alpha-rewrite ledger requires a line for a bulk port, add that line
   after reading the ledger's header. Do not add a crate dependency. The
   licence list is the cleanroom list (MIT, Apache-2.0, BSD, zlib, ISC, CC0,
   BSL-1.0, Unlicense). GPL, LGPL and AGPL are out.

Provenance for the papers and for the pinned tree is appended by the spec lane.
GTAO and the meshlet DAG already have rows. Do not duplicate them.
