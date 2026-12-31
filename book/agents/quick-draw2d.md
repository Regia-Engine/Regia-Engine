# Quick draw 2D list: the instanced HUD fast path

`regia_quick::draw2d` is an instanced 2D draw list for HUDs and menus that redraw every frame. A
frame is a flat list of instances: rounded boxes, box outlines (rings), anti-aliased segments,
glyphs of shaped text and images. The layer draws the whole list with one pipeline, one shader
(`draw2d.wgsl`) and one draw call per change of image slot (a list with no image, or images of
one slot, is one draw call). Glyphs live in a paged atlas: a glyph is rasterized and its
page uploaded once, then only looked up. Once its buffers have grown, a steady frame allocates
nothing and uploads only its instances (80 bytes each).

It does not replace `Draw` ([quick draw](quick-draw.md)), which tessellates paths, meshes and
transformed shapes. Nothing in the list is an entity, so read it with `quick.draw2d_stats` and
look at it with `seeing.screenshot`.

## What the list held last frame

`quick.draw2d_stats`:

```json
{}
→ { "frame": 240, "instances": 57,
    "by_kind": { "box": 12, "outline": 3, "segment": 8, "glyph": 33, "image": 1, "triangle": 0 },
    "atlas_pages": 1, "glyphs_cached": 21, "glyphs_rasterized": 22, "glyphs_refused": 0,
    "pages_staged": 1, "bytes_uploaded": 4560, "instance_capacity": 262144,
    "layer_frames": 239, "draws": 1, "pipelines": 1, "buffers": 2, "textures": 4,
    "blend_space": "linear", "display_fallback": false,
    "tiles": { "dirty_regions": false, "tiles": 0, "painted": 0, "dirty": 0, "runs": 0,
               "painted_runs": 0, "redrawn_instances": 0, "redrawn_total": 0, "clean_frames": 0 } }
```

- `by_kind` counts the instances of the last extracted list. `box` includes soft, linear-gradient and
  radial-gradient boxes; `triangle` counts filled triangles (markers, cones, diamonds).
- `glyphs_cached` is the number of glyphs in the atlas. `glyphs_rasterized` counts cache misses
  since start, blank glyphs (spaces) included once. On a steady HUD it stops growing after the
  first frame; a value that keeps climbing means the text changes size or the atlas recycles
  pages.
- `glyphs_refused` counts glyphs not drawn because every atlas page held glyphs the same frame
  had already drawn (too many sizes in one frame).
- `pages_staged` counts atlas pages handed to the layer for upload.
- `bytes_uploaded` is what the layer wrote to the GPU in its last draw (instances, new atlas
  pages, new images, the uniform when the target size changed). A steady frame uploads only its
  instances. It is one frame behind the list, because the layer draws after extraction.
- `draws` is the instanced draws the layer recorded in its last draw: one per run of instances that
  sample one image slot, so a list that alternates two image slots between instances draws more
  often than one that draws each slot's images together. With dirty regions on it counts those
  runs in each redrawn run of tiles, and is 0 on a frame that redraws nothing.
- `layer_frames`, `pipelines`, `buffers` and `textures` count what the layer did and created.
  `pipelines` is one per target format. After `warm` these stay flat. A growing `buffers` means
  the instance buffer grew (it grows by powers of two and never shrinks).

An app without `Draw2dPlugin` answers `NOT_FOUND` (`F0003`).

## Dirty regions

With dirty regions on (the default under `Draw2dPlugin`; `Draw2dLayer::set_dirty_regions` for a
shell's own layer), the layer keeps a retained UI target and hashes the list per screen tile, 256 × 64
pixels by default. A tile whose instances did not change keeps last frame's pixels: it is not redrawn
and nothing is uploaded for it. Changed tiles merge into runs per tile row and redraw scissored, and a
composite blends the painted tiles of the UI target over the frame. The result carries a `tiles` object:

```json
{ "tiles": { "dirty_regions": true, "tiles": 136, "painted": 21, "dirty": 1, "runs": 1,
             "painted_runs": 14, "redrawn_instances": 3, "redrawn_total": 412,
             "clean_frames": 230 } }
```

- `tiles` is the grid size (columns × rows) and `painted` the tiles any instance touches.
- `dirty` and `runs` are what the last draw redrew: on a steady HUD both are 0 and `bytes_uploaded` is
  0. A changed value redraws its own tiles, usually one run in one tile row.
- `painted_runs` is the runs of painted tiles per tile row: the composite blends only those.
- `redrawn_instances` is the instances that touch a dirty tile (the ones uploaded and drawn).
- `redrawn_total` counts tiles redrawn since start and `clean_frames` the draws that redrew nothing.
  A `clean_frames` that never grows on a HUD that should be still means something changes every frame
  (an animated value, a text reshaped at another position).
- A resize, a recycled atlas page or a refilled image slot redraws every tile once.

All zero with dirty regions off (`Draw2dSettings { dirty_regions: false, .. }`).

## Blend space

`blend_space` says where translucent instances blend (ADR-16463). Set it with
`Draw2dSettings { blend_space, .. }` or `Draw2dLayer::set_blend_space` on a shell's own layer.

- `"linear"` (the default) blends in linear light, like the rest of the frame. A half-transparent
  panel over a dark scene looks lighter than the same panel in an image editor.
- `"display_srgb"` blends display (sRGB-encoded) values: `out = src × a + screen × (1 − a)` per
  channel in display bytes, within one byte of what an image editor or a browser shows, with alpha 0
  and 255 exact. Image and color-glyph texels count as display values premultiplied in display space.
  On an 8-bit unorm target the hardware blend does it directly. On an sRGB or float target the layer
  copies the frame under the painted tiles first, so that target needs `COPY_SRC` usage; an HDR value
  under the HUD is clipped to 1 where a translucent instance covers it.
- `display_fallback: true` means the target could not be copied (no `COPY_SRC`, multisampled, or
  smaller than the draw): the layer drew in linear blend instead and logged a warning once.

## Assert on it

The same object is the `QuickDraw2d` resource of `play.wait_until` and `play.expect`
([testing](testing.md)):

```json
{ "assertions": [
  { "name": "HUD text drawn",
    "condition": { "resource": "QuickDraw2d", "path": "by_kind.glyph", "op": "gte", "value": 1 } },
  { "name": "no glyph lost",
    "condition": { "resource": "QuickDraw2d", "path": "glyphs_refused", "op": "eq", "value": 0 } },
  { "name": "a still HUD redraws nothing",
    "condition": { "resource": "QuickDraw2d", "path": "tiles.dirty", "op": "eq", "value": 0 } }
] }
```

## How a game draws with it

ECS apps add `Draw2dPlugin` after `RenderPlugin` and push through `ResMut<Draw2d>` in `Update`.
The list is cleared in `PreUpdate` and drawn as a window overlay layer above the quick layer and
under the runtime UI. Coordinates are physical pixels of the window, origin top-left, +Y down.
Shells that own their loop keep a `Draw2dList` and a `Draw2dLayer`: `warm` at load, then
`begin_frame`, push, `end_frame` and `draw_list` each frame.

- `push_box(rect, color, radius)`: a filled box. A radius of half a square's side draws a disc.
- `push_soft_box(rect, color, radius, feather)`: a box whose edge fades over `feather` pixels
  (a scrim or veil; a halo on a disc). It counts as a `box`.
- `push_gradient_box(rect, from, to, radius, horizontal)`: a linear gradient fill (a strip or a
  bar). It counts as a `box`.
- `push_radial_gradient_box(rect, inner, outer, radius)`: `inner` at the centre fading to `outer` on
  the inscribed ellipse (a halo with a coloured core). It counts as a `box`.
- `push_triangle(a, b, c, color)`: a filled, anti-aliased triangle of either winding (markers,
  cones, arrow heads). It counts as a `triangle`; collinear corners draw nothing.
- `push_outline(rect, color, radius, thickness)`: a band inside the box edge (a ring on a disc).
- `push_segment(a, b, width, color)` and `push_round_segment`: anti-aliased lines with butt or
  round caps (crosshairs, brackets, pointers, markers).
- `push_text(fonts, shaped, origin, color)`: a run shaped once with `TextSystem::shape` and kept.
  Shaping allocates, so a HUD shapes when the string changes, not every frame.
- `push_image(slot, rect, uv, tint)`: part of one of the 16 image slots (`IMAGE_SLOTS`,
  `Draw2dImage(0)` to `Draw2dImage(15)`), filled with `set_image(slot, image)`. Each slot is its own
  texture of its own size, and filling one leaves the others alone, so a menu keeps its background,
  atlas and font images and swaps one panel slot on a screen change. A slot past the last draws
  nothing and logs one warning; `try_push_image` and `try_set_image` return
  `Draw2dImageError::SlotOutOfRange` instead. Draw images of one slot next to each other where the
  order allows: each change of slot between image instances is one more draw call.
- `set_clip(Some(rect))`: clips the instances pushed after it.

`HudLayer` (`regia_quick::draw2d::hud`) wraps a list for one frame with screen anchors and HUD
elements: `place(anchor, margin, size)` (nine `HudAnchor`s, margins measured inward, times the UI
scale), `panel`, `scrim`, `veil`, `halo`, `strip`, `bar`, `line`, `bracket`, `ring`, `disc`, `outline`,
`crosshair`, `plus`, `pointer`, `triangle`, `diamond`, `arrow` (filled marks), `glow` (a radial disc), `text` (with `TextAlign::Left`, `Center` or `Right` of its anchor),
`block` and `image`. The `hud_draw2d` sample is a complete HUD built with it.

The list draws the same instances into every window the overlay runs for, and the retained
target's painted tiles are blended every frame (the frame under them is new); see ADR-10238.

## See it

`seeing.screenshot` includes the list from a visible or hidden window; a headless
`target: "offscreen"` capture includes it with `window_layers: true`, like the quick layer.

## One list per window

Pushes through `Draw2d` that do not name a window stay on the unscoped list. That is the list
`quick.draw2d_stats` reports. `Draw2d::draw_for_window(window)` returns a separate list.
Nothing copied from one window's list appears on another, and an unscoped push is not copied
onto those lists. See [per-window 2D draw lists](draw2d-windows.md) (ADR-10470).

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
quick.draw2d_stats
```
