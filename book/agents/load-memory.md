# Load memory: the staging flush

A level's first frame uploads every new material texture and mesh. wgpu copies each
`write_texture` / `write_buffer` into a staging buffer of its own and keeps it until the next
submit, and the renderer submits once per frame. Before ADR-1346 the whole level's textures sat in
staging at once, on top of the CPU copies the materials hold: the partner map pak (4.9 GiB of
textures) peaked at about 9 GiB of RSS.

The staging flush bounds that. The renderer counts the bytes written on a thread since its last
submit; at the cap it submits the pending writes on their own, and the frame path waits for its
previous flush before it writes more. A load then holds about two caps of staging (one the GPU
copies while the CPU fills the next) instead of the level.

The frame draws the same pixels: wgpu applies every pending write before the next submit's
command buffers, so a write moved into an earlier submission changes what no pass reads
(`a_frame_flushed_at_every_write_draws_the_same_pixels`). A steady frame writes far less than the
cap and never flushes.

## Read

`seeing.memory_report` carries the flush and the process peak RSS next to the GPU categories:

```json
seeing.memory_report { "top": 3 }
→ { "available": true, "backend": "Vulkan", "rss_bytes": 2491..., "peak_rss_bytes": 5372...,
    "staging": { "cap_bytes": 134217728, "flushes": 38, "flushed_bytes": 5100273664,
                 "waits": 37, "peak_pending_bytes": 139460608 },
    "categories": { ... }, "labels": [ ... ] }
```

- `peak_rss_bytes`: the process's peak resident set. Linux and Android report `VmHWM`; Windows
  reports the peak working set, macOS `ru_maxrss` (ADR-5860). `null` on other targets and when the OS query fails.
  It never goes down, so compare two settings in two processes.
- `staging.cap_bytes`: the cap in force (`0` = the flush is off).
- `staging.flushes`, `staging.flushed_bytes`: flushes since start and the bytes they moved.
- `staging.waits`: flushes that waited for the flush before them. Set-up writes through handles
  that do not know their device flush without waiting, so `waits` can be lower than `flushes`.
- `staging.peak_pending_bytes`: the most bytes ever written on one thread between two submits:
  the largest staging wgpu held at once for one thread. With the flush on it stays at most the cap
  plus the largest single write; with it off it is about the largest first frame's upload.

## Set the cap

- Default 128 MiB.
- `REGIA_STAGING_FLUSH_MIB=<MiB>` sets it at start; `0` or `off` turns the flush off (the
  behavior before ADR-1346, for A/B runs).
- A host calls `regia_render::set_staging_flush_cap(Some(bytes))` before a level load (for
  example lower on a handheld or a phone), and `set_staging_flush_cap(None)` to go back to the
  environment or the default.

Each flush is one empty submit and, on the frame path, one wait for the previous flush, which is
normally already done. A smaller cap means more of them.

## Measure

- `pak_load_bench load --paks DIR --frame 1280x720` (a shipped map from paks) and
  `load_rss_bench [--materials 64] [--side 2048]` (a synthetic scene of distinct BC7/BC5 chains,
  no content needed) print the peak RSS before and after the first frame. Run each with
  `REGIA_STAGING_FLUSH_MIB=0` and without, in separate processes.
- `docs/evidence/perf/load-rss-20261021/ab.sh` runs both, alternating, under the GPU lock.

Related: `seeing.memory_report` on the [seeing](seeing.md) page (GPU memory by category),
`render.memory_budget` (load sets against a tier budget), and
`docs/evidence/perf/memory-20261007.md` (the partner game memory budgets).

## Host memory budget (ADR-7891)

The renderer draws an uploaded mesh from its GPU buffers; the CPU copy is only needed again by a
CPU reader, after device loss, or when the GPU copy is evicted. A host that keeps its meshes in a
`regia_render::host_memory::HostMeshStore` gets a cap on those copies:

- `insert_pak(reader, asset_id)` loads a cooked mesh and keeps the pak source; `insert_owned(..)`
  keeps a procedural mesh (never dropped, counted as `unsourced_bytes`).
- Each frame: `prepare(&renderer, &quality, draws)` re-reads the dropped copies the frame needs,
  `frame_mesh(..)` builds each `FrameMesh` (a dropped copy is a *resident draw*: empty slices, drawn
  from the GPU buffers), and `after_frame(&renderer)` drops copies least recently drawn first until
  `cpu_mesh_bytes` fits the budget.
- `pin(id)` / `unpin(id)` mark a CPU consumer (a collider build, picking, CPU skinning or morphs, a
  mask decal or scalar overlay); a pinned mesh is never dropped. `cpu_geometry(id)` serves a late
  reader (re-read from the pak when dropped).
- After a submitted frame, eviction requires a drawable GPU copy. The store keeps mesh bytes while the visibility buffer,
  DDGI probes, the traced sun, ReSTIR GI or lightmap receivers need them. Emissive mesh lights,
  surface graphs and transmissive materials also keep their mesh bytes. A frame above the cap
  counts as an over-budget tick. Before upload, use the loading checkpoint described below.
- A shared image with after-upload retention and a reload source is eligible for eviction during loading (ADR-13217). Report other texture payloads through `set_cpu_texture_bytes`.

The budget is `RenderProfile::host_memory` (per preset: Mobile Low 128/64 MiB; Mobile High, Deck and
Desktop Low 512/256 MiB; Desktop High 1536/512 MiB; Desktop Ultra and Cinematic 3072/1024 MiB, mesh/texture),
unless the process-wide override is set.

| Method | Params | Answers |
|---|---|---|
| `render.set_host_budget` | `cpu_mesh_bytes` (integer, optional), `cpu_texture_bytes` (integer, optional), `clear` (boolean, optional) | the `host` block below; a side left out keeps its value, `clear: true` removes the override |
| `render.memory_budget` | Optional `tier` and `set` strings, or `host_only: true` | The default reply includes the GPU budget, admission and `host`. The host-only reply includes `host`, `rss_bytes` and `peak_rss_bytes` before a device exists. An unlimited budget side is `null`. |

Errors: `host_budget_bad_params` (INVALID_PARAMS): no byte value and no `clear`, a byte value that is
not a whole number of 0 or more, a `clear` that is not a boolean, or `clear` with byte values.

```json
{"jsonrpc":"2.0","id":7,"method":"render.set_host_budget","params":{"cpu_mesh_bytes":67108864}}
{"jsonrpc":"2.0","id":8,"method":"render.memory_budget","params":{"tier":"deck"}}
```

`tier` is `minimum` (the default), `deck`, `desktop_high` or `integrated_low` (the integrated-GPU floor: 2.5 GiB RAM,
1.5 GiB GPU memory; the budget a host running Very Low admits against, ADR-8878).

`mapped_touched_bytes` is the size of the pak entries read through the pak's memory mapping: those
file pages count in the process RSS while the pak is mapped (clean, reclaimable), so compare RSS with
`cpu_mesh_bytes + mapped_touched_bytes`. The same counters are in `regia_render::memory_report`'s
`MemoryReport::host` and in the telemetry window record's `memory.host`.

Tests: `cargo test -p regia_render --test host_mesh_budget` (512 MiB drawn under 64 MiB, resident
draws pixel-equal, re-read after the GPU copies go, a pinned mesh kept) and `--test host_mesh_rss`
(process RSS growth within the derived bound, Linux).

## Enforce RAM limits before the first gameplay frame

1. Create one `HostMeshStore` for the scene with the profile's `host_memory` budget and
   call `trim_loading()` before starting the preload. This installs the profile's texture
   cap for shared images in the process. For an explicit process override, call
   `render.set_host_budget` with both byte caps before the first decode.
2. Use one `SharedImage` per distinct texture and color space. Give it an `ImageReload`
   callback over an asset ID, path, or compact recipe, then select `CpuRetention::AfterUpload`
   **before** placing it in a material. Clone the image handle into the material slots.
   Call `SharedImage::from_reload` instead when dimensions are available before decoding.
   For cooked content, `regia_render::cooked_model::load_reloadable_texture(reader, id, srgb)`
   reads a cooked image or compressed mip chain, detects its dimensions and registers its
   backing automatically. Share one `Arc<PayloadReader>` across the preload. Attach the
   image as `MaterialImage::Shared` in the matching `LabMaterial::images` slot, or use
   `GraphTexture::from_shared` in a graph. Release any original `LabTexture`, cooked
   chain or loader-side pixel cache after transfer. A shared slot takes precedence when
   drawing but cannot free a second owner of the original bytes.
   Bound the number and size of simultaneous decodes. The callback must recreate the same
   pixels or cooked mip chain. Capturing the original pixel buffer would keep it in RAM.
3. Insert pak meshes incrementally. Pin geometry a CPU consumer still needs. Call
   `trim_loading()` between batches, before borrowing mesh slices. Unpinned backed meshes
   can go cold before any upload. Call `prepare` for the next batch of draws, then
   `frame_mesh`, submit and `after_frame`. Size that batch for the temporary copies
   `prepare` will restore. Procedural meshes stay resident.
4. Query `render.memory_budget {"host_only":true}` between batches, even before device
   creation. The response includes `rss_bytes` and `peak_rss_bytes` (`null` when unavailable).
   A host whose loader blocks agent dispatch can sample `host_memory_counters()` and
   `process_rss_bytes()` directly at the same checkpoints. Compare `host.retained_host_bytes`
   and `host.upload_staging_bytes` with the loader's remaining headroom. Leave room for the next decoded asset, its upload,
   allocator overhead, driver allocations and game-owned caches. On Linux, compare peak
   process RSS with the cgroup's `memory.peak` and `memory.events`.

| Field inside `host` | Bytes attributed |
|---|---|
| `decoded_texture_bytes` | Resident RGBA8 and cooked mip payloads on shared images. Clones of a handle count once. Two independently created images can refer to the same backing allocation. |
| `cpu_texture_bytes` | Shared image sources plus other texture bytes explicitly reported through `set_cpu_texture_bytes`. Report only textures outside shared images through that setter. |
| `cpu_mesh_bytes` | Vertex and index allocations in all host mesh stores. |
| `retained_host_bytes` | `cpu_texture_bytes + cpu_mesh_bytes`. |
| `upload_staging_bytes` | Bytes written through tracked queues since the writing thread's last submit, summed across active threads. Driver padding, submitted transfers and direct writes to raw queues are outside this counter. |

A tighter process override trims eligible textures immediately. The budget evicts the oldest
eligible image identities until the cap fits or only protected sources remain. A clone continues
to bind the same texture. A cache miss reloads it on the uploading thread. For a CPU reader,
use `reload_source()` and keep the returned pixel or chain allocation from `pixels()` or
`compressed()` while reading. An explicit cold read can displace other eligible sources;
allow headroom for one image larger than the cap. Caller-held allocations can outlive eviction.
To protect a CPU consumer across concurrent trims, set retention to `Keep` before reloading
and restore `AfterUpload` once the reader finishes. A failed reload returns an error to CPU
callers. On an upload miss the renderer logs the failure and uses the slot fallback.

Use `cargo test -p regia_render --test host_texture_loading` for the pre-upload check.
The ignored `texture_heavy_scene_loads_within_2500_mib` case loads 48 distinct 4096²
RGBA8 material images, 3072 MiB in total, under a 256 MiB source cap. Build the test
binary first, then run that case under `MemoryMax=2500M` and `MemorySwapMax=0`. Set
`REGIA_DRAW_TEXTURE_SCENE=1` on a discrete GPU to draw all 48 textured tiles and compare
the readback with a one-texel control for each material.

For a Linux reproduction, copy the executable path printed by Cargo into `test_binary`.

```sh
cargo test -p regia_render --test host_texture_loading --no-run
test_binary="target/debug/deps/host_texture_loading-<hash printed by Cargo>"
systemd-run --user --wait --pipe --collect \
  -p MemoryMax=2500M -p MemorySwapMax=0 --working-directory="$PWD" \
  /usr/bin/time -v "$PWD/$test_binary" \
  texture_heavy_scene_loads_within_2500_mib --exact --ignored --nocapture --test-threads 1
```
