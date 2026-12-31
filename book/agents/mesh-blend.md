# Mesh blend (screen-space seams)

Rocks, props and cliff pieces meet sand, terrain or each other on a hard pixel edge. Mesh
blend softens that seam in screen space. A pixel whose object id differs from a neighbour,
and whose depths are close, is an edge. A jump flood spreads the edge across a band a few
pixels wide, and the resolve mirrors colour from the other side of the edge. The mix never
fully replaces the pixel (the weight is at most one half) and falls to zero at the far side
of the band, so the interior of a mesh is unchanged. Where a pixel has no edge, the pass
keeps the colour it already had.

Depths count as close when the absolute difference is at most 8 % of the larger depth (and
at least a tiny floor), so a rock sitting in the sand blends and a rock floating well in
front of a wall does not. Each material carries an optional width in pixels, `mesh_blend_px`,
from 0 to 16. Zero, or a file that omits the field, does not blend. The width is the band on
that material's side of the edge; the wider of the two sides sets the band.

The pass is off on every preset and on the lab and editor baselines (`RenderProfile::mesh_blend`,
`FrameQuality::mesh_blend`). A beach scene turns it on through `render.set_mesh_blend`. It
runs only on a single-sample frame. A multisample frame, a probe capture and an offscreen
tile leave it off, so those targets are unchanged. The forward path writes an object-id
target only while the pass is on, so a default frame does not allocate it and does not change
a pixel. The visibility buffer already stores an id; the pass reuses that when the visibility
path ran this frame at the same size.

Skinned, morphed, animated, vertex-offset and indirect draws are not given an id on the
forward path, so their seams are not blended. Sand and terrain that are not in the id pass
read as id 0 and still act as the other side of a seam when the mesh beside them has a width.

## Toggle and compare

`render.set_mesh_blend { "enabled": true }` returns
`{ "before": { "enabled", "active" }, "after": { … } }`. `active` is false when the frame is
multisampled, even with `enabled: true`. `enabled` missing or not a boolean is `F0002`. An
app with no `RenderSettings` is `F0003`. A/B it like any look change:

1. `seeing.screenshot` (target `"offscreen"`) → `off.png`
2. `render.set_mesh_blend { "enabled": true }`, `play.step`, `seeing.screenshot` → `on.png`
3. `seeing.compare_images` on the two; set `enabled` back to `false`.

Look for: the hard line where a rock meets sand, or two props meet, replaced by a short blend
of the two colours. A blend that crosses a depth gap (a prop in front of a far wall) or that
darkens the middle of a mesh is a bug; report the screenshot.

## Cost

One id raster (only while the pass is on), one visibility copy when that buffer ran, a
prepare dispatch, four expand steps and two fullscreen passes. The id target is `R32Uint`.
Measure with the pass off and on; off allocates nothing and writes no pixel.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
render.set_mesh_blend {"enabled": true}
```
