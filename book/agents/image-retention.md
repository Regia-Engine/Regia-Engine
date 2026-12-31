# Shared image CPU retention

A `SharedImage` keeps its RGBA8 bytes and cooked block chain in memory for its whole life by default. Once a renderer
has uploaded the image, the GPU texture is what draws, and the CPU copy only costs memory. With
`CpuRetention::AfterUpload` the image drops that copy right after the upload, and rebuilds it from a reload source
when a renderer needs it again (ADR-10908, partner request R47).

<!-- ignore-reason: needs a GPU device, a renderer and a host's image cache -->
```rust,ignore
use regia_render::{CpuRetention, ReloadedImage, SharedImage};

let image = SharedImage::new(w, h, Vec::new(), Some(bc7_chain), true)?
    .with_reload(move || {
        // A local read: the player's cache, the VFS, the packed asset.
        let chain = load_bc7_from_cache(&path).map_err(|e| e.to_string())?;
        Ok(ReloadedImage { rgba: Vec::new(), compressed: Some(chain) })
    })
    .cpu_retention(CpuRetention::AfterUpload);
// Put `image` in as many materials as you like (MaterialImage::Shared, GraphTexture::from_shared).
```

`SharedImage::from_reload(width, height, srgb, source)` builds an image whose bytes are not in memory at all until
the first renderer binds it.

## What happens

1. A renderer binds a material that holds the image. It takes the image's bytes, uploads them (the cooked chain when
   the device can sample it, else the RGBA8 level, else the chain decoded to RGBA8), and drops them.
   `queue.write_texture` has already copied them into the queue's staging memory.
2. Every other material that holds the image, in that renderer, binds the same GPU texture. No bytes are needed.
3. A renderer that does not hold the texture asks the image's `ImageReload` source for the bytes again, uploads
   them and drops them again. That covers a second renderer, a renderer on a recreated device, and a texture that
   came back after its last material was evicted.

The settings live in the shared allocation. They apply to every clone and every material that holds the image, and
the image keeps its identity (`SharedImage::identity`, `generation`), so no material rebuilds and none binds a
placeholder.

Without a reload source, `AfterUpload` retains its CPU bytes so a second renderer or a recreated
device still uploads the valid image instead of falling back to a placeholder. Attach
`with_reload` (or use `from_reload`) whenever the bytes should be dropped after upload. If a
reload source fails on a later upload, the renderer logs a warning and that slot draws its
placeholder.

## Checking it

| Call | Answers |
|---|---|
| `FrameRenderer::image_resident(&image)` | This renderer holds a GPU texture uploaded from the image. |
| `image.source_resident()` | The CPU bytes (RGBA8 or the chain) are in memory now. |
| `image.source_bytes()` | How many bytes of CPU source the image holds now. |
| `image.reload_count()` | How many times the reload source rebuilt the bytes. |
| `image.retention()`, `image.has_reload()` | The settings. |
| `image.reload_source()` | Brings released bytes back now (for a CPU consumer such as the path tracer). |

The texture memory report (`assets.texture_memory`, `FrameRenderer::texture_memory`) lists the GPU texture as before.
The image's own CPU cost is `source_bytes()`.

## Rules and limits

- **Set the retention before the image goes into a material graph.** `GraphTexture::from_shared` takes the cooked
  chain of a `Keep` image along as its fallback, and that copy would keep the bytes alive.
- **An `AfterUpload` image uploads under its own key.** A `Keep` image's cooked chain uploads once per chain
  allocation, so two images sharing one `Arc<CompressedTexture>` share a GPU texture. An `AfterUpload` image's
  texture is keyed by the image, so two such images that share one chain upload it twice. Share the `SharedImage`,
  not the chain.
- **The reload runs on the frame thread.** It runs inside the upload of the frame that first binds the image in that
  renderer (span `shared_image_reload`). Keep it a local read. Decode work belongs in the cook.
- **CPU consumers see the release.** `pixels()` is empty and `compressed()` is `None` while the bytes are gone. The
  reference path tracer then samples nothing for that slot. Call `reload_source()` first if you need them.
- `pixels()` returns the shared `Arc<[u8]>` instead of a borrowed slice: bytes can now be dropped while a clone
  holds the image.

Check loading residency with `render.memory_budget {"host_only":true}`. A host texture budget can evict an
after-upload image with a reload source before its first upload. See [Load memory](load-memory.md#enforce-ram-limits-before-the-first-gameplay-frame).
