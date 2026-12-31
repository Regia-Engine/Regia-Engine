# Web virtual geometry (agents)

Use `render.get_webvg` to check the host's device limits and page residency.
The experimental switch is off by default. In the browser it changes the device
request, and the viewer still draws the product. The browser has no pack loader
or shaded visibility pass yet (spec 147 § 5, ADR-15788 and ADR-16978).

| Method | Permission | What it does |
|---|---|---|
| `render.get_webvg` | read | The path's status: `{ enabled, backend, isolated, arena_bytes, resident_pages, limits_ok, codes }`. |
| `render.set_webvg` | edit_scene | Turn the switch on or off: `{ enabled }`, answers `{ before, after }` (two statuses). |

```sh
regia agent call render.get_webvg '{}' --project <project>
regia agent call render.set_webvg '{"enabled": false}' --project <project>
```

## The status

| Key | Meaning |
|---|---|
| `enabled` | The switch. On does not mean the path draws: see `limits_ok`. |
| `backend` | `webgpu`, `webgl2` or `absent`. `absent` means this app has no web visibility path. |
| `isolated` | Whether the page is cross-origin isolated. Without isolation, pages decode on the calling thread. |
| `arena_bytes` | The page arena's size in bytes. 0 with no pack open. |
| `resident_pages` | Pages decoded and held in the arena. 0 with no pack open. |
| `limits_ok` | Whether the device passed the limits gate below. |
| `codes` | The path's current problems, as the codes under [Codes](#codes). Empty when there are none. |

- When `enabled` and `limits_ok` are both true, a host can attach a pack session.
  Check `resident_pages` to see whether the host has actually loaded geometry.
- `render.set_webvg { "enabled": false }` closes the open pack: the next status has `resident_pages: 0` and
  `arena_bytes: 0`. Turning the switch on again does not reopen it; the host opens a pack.
- The switch is not saved.

## Cooking a pack

The asset pipeline can produce meshlets and their companion pack in one call.
Pass `true` as the last argument to
`regia_asset_pipeline::meshlet_cook::cook_meshlet_sub_assets_with_options`.
The existing `cook_meshlet_sub_assets` entry point keeps web output off.

If a mesh changes during a native-only cook, the previous `.vgpack` can still
exist on disk. Run the opt-in cook before publishing a pack. It checks that
the cache key covers both outputs for the same mesh and rebuilds a stale pair.

## The limits gate

The path needs a WebGPU device with compute shaders and at least 8 storage buffers per shader stage, a
134217728-byte storage binding, a 268435456-byte buffer, 256 invocations per compute workgroup and 16384 bytes of
workgroup storage. These are the WebGPU core defaults, so the path asks for nothing above core: no 64-bit
atomics, no timestamp queries, no `shader-f16` and no subgroups.

- A WebGL2 device has no compute shaders and no storage buffers. It never builds the visibility pipelines:
  `limits_ok` is false and, with the switch on, `codes` holds `webvg_limits`.
- Small triangles go through the two-word software raster (one `atomic<u32>` for depth, one for the id), up to
  64 pixels on a side. Larger ones go through indirect draws. Every indirect draw has `firstInstance` 0; the
  cluster's index is read from a buffer.
- The native resolve needs 11 storage buffers. An 8-buffer device reports the
  storage-limits fallback.

## Codes

`codes` in the status holds these strings, sorted. They are status, not errors of the call: `render.get_webvg` and
`render.set_webvg` answer with a status whenever their params are valid.

| Code | Meaning |
|---|---|
| `webvg_unavailable` | The module was not built into this app. |
| `webvg_limits` | The switch is on and the device is below the limits gate. |
| `webvg_isolation_unavailable` | The page is not cross-origin isolated, so pages decode on the calling thread, one per turn. A mode, not a failed frame. |
| `webvg_range_denied` | A Range request did not return status 206 with the bytes asked for. |
| `webvg_decode` | A decoded page is not a mesh. |
| `webvg_pack_unsupported_version` | The pack's header is not a version 1 header, or breaks a version 1 rule. |
| `webvg_pack_newer_version` | The pack's version is greater than 1. |
| `webvg_pack_hash` | The pack's BLAKE3 hash does not match its bytes. |
| `webvg_page_truncated` | A page's payload ends inside its coded block. |
| `webvg_page_symbol` | A page's coded block is not a version 1 page. |
| `webvg_arena_exhausted` | The pages the current view needs do not fit in the arena. Refinement stops and the pages already loaded keep drawing. |

## Errors

- `invalid_params` (`F0002`): `enabled` is missing or not a boolean.

## In Rust

- `regia_render::visbuffer::webvg_web::WebvgPath` is the resource the two methods read. A world without it
  answers `enabled: false`, `backend: "absent"`.
- `check_webvg_limits(&limits, compute)` is the gate. `request_webvg_device(&adapter)` asks for a device at the
  gate's limits and leaves the viewer's own device request unchanged.
- `WebvgSession` picks pages for a view and decodes them into the arena; `WebvgVisibility` uploads them and
  records the passes.

## The web player

`RegiaViewer.create(canvas, { webvg: true })` turns the switch on for a web player built with the `webvg`
Cargo feature of `regia_web`. `stats().webvg` holds the status keys above.

- Off, the default, asks for the viewer's device (WebGL2's limits) and draws with the viewer, exactly as a
  player without the option does.
- On, the player runs the limits gate on the WebGPU adapter before it asks for a device. An adapter that
  passes is asked for one device at WebGPU core limits, and the viewer draws on that device too. A browser
  adapter serves one device request and a canvas holds one device's context, so the player does not keep a
  second device beside the viewer's.
- An adapter that fails the gate, a refused core-limits request and a canvas on WebGL2 all log `webvg_limits`
  in the page's console, report it in `codes`, and draw the viewer on the viewer's device.
- A player built without the feature logs and reports `webvg_unavailable`, with `backend: "absent"`, and
  draws the viewer.
- The player does not open a pack yet: `arena_bytes` and `resident_pages` are 0, and the product is drawn by
  the viewer in every case.

## See also

- [Web player](web-player.md): the viewer the path falls back to.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
render.get_webvg
render.set_webvg { "enabled": false }
```
