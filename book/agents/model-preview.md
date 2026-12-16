# Model preview: placed and tinted parts on the viewer stage

A downstream model viewer explodes an assembly, hinges a door or highlights a selection by changing
how each part of one loaded model is drawn, not by editing the model. The off-screen viewer stage
takes a model matrix and a per-instance override for every part, so those edits reuse the part's
geometry and material resources: moving or tinting a part uploads no mesh and copies no material or
texture.

## `editor.model_preview`

Read-only. It loads the file with the per-node view ([Model nodes](model-nodes.md)), draws the
visible parts on the viewer stage (key light, backdrop, editor quality) and returns a PNG. Params:

- `path` (string, required): project-relative `.glb`/`.gltf`.
- `placements` (array): the edits, below. Parts no entry names draw as authored.
- `lod` (integer): keep only this level of `<name>_LOD<n>` nodes. Default: every level.
- `yaw`, `pitch` (numbers, radians): orbit. Defaults 0.6 and 0.35.
- `pad` (number, meters): added around the authored bounds when framing. Default 0.
- `width`, `height` (integers, 16 to 2048): image size. Defaults 320 and 240.
- `debug_view` (string): stage debug view mode. Default `lit`. Supported values: `lit`,
  `uv_checker`, `texel_density`, `normals`, `material_id`, `wireframe`, `unlit`, `base_color`,
  `roughness`, `metallic`, `ambient_occlusion`, `overdraw`, `mip_level`. Reuses `regia_render`'s
  `debug_surface`, `debug_view`, `debug_shading`, and `LightsViews` paths directly (no second
  shader). `normals` draws world-space shading normals (incorporating bound normal maps, so
  shading normals differ from geometric normals when a non-flat normal map is bound).
- `tile_m` (number): checker cell edge in meters for `debug_view: uv_checker` (`<= 0` lays out
  four cells per UV unit). Default 0.25.
- `target_px_per_m` (number): target texel density in pixels per meter for `debug_view:
  texel_density`. Default 512.
- `tolerance` (number): relative tolerance band for `debug_view: texel_density` (`0.1` = ±10 %).
  Default 0.1.

The camera frames the authored bounds (plus `pad`) whatever the placements are, so the camera does
not move between calls and a part moved far away can leave the frame. Raise `pad` for an explode.

A placement is an object:

| field | meaning |
|---|---|
| `node` (required) | the glTF node index, as `editor.model_nodes` lists it |
| `part` | the part ordinal in that node (`parts[]` of `editor.model_nodes`); omitted: every part of the node |
| `space` | `model` (default): translate, rotate and scale are in the model's frame, so a turn pivots on the model origin. `node`: they are in the node's own frame, so a turn pivots on the node's origin (a hinge at its authored joint) |
| `translate` | `[x, y, z]` meters |
| `rotate` | `[x, y, z]` Euler degrees, applied X then Y then Z |
| `scale` | a number, or `[x, y, z]` |
| `tint` | linear RGBA multiplier from 0 to 1 per channel; alpha multiplies the coverage |
| `alpha` | ghost coverage from 0 to 1; below 1 the part draws alpha-blended |
| `xray` | draws the part over everything, alpha-blended |

A later entry replaces an earlier one for the same part. An entry with no placement and no tint
leaves the part as authored.

```json
{ "method": "editor.model_preview",
  "params": { "path": "models/rover.glb", "pad": 1.0,
    "placements": [
      { "node": 4, "translate": [0, 0.8, 0] },
      { "node": 7, "space": "node", "rotate": [0, 0, -70] },
      { "node": 2, "part": 0, "tint": [1.0, 0.25, 0.25, 1.0] },
      { "node": 9, "alpha": 0.3 } ] } }
```

Returns `{ path, width, height, mime, png_base64, debug_view, bounds, objects, loaded_maps }`:

- `debug_view`: the active stage debug view mode (`"lit"` when omitted).
- `bounds`: the `{ min, max }` the camera framed.
- `objects[]`: one entry per drawn part, in stage order (nodes in glTF node order, parts in
  material order): `object_key`, `node`, `part`, `placed` (a placement named it), and `override`
  (`tint`, `alpha`, `xray` as drawn). `object_key` is the part's stable identity on the stage
  (below). Collision hulls and nodes the `lod` filter left out are not drawn and not listed.
- `loaded_maps[]`: truthful loader-side texture binding report for every glTF material and slot
  (`base_color`, `normal`, `orm`, `occlusion`, `emissive`):
  - `material` (string), `material_index` (integer), `slot` (string)
  - `requested` (bool): whether the glTF material JSON assigned a texture to the slot
  - `bound` (bool): whether the viewer loader actually decoded and bound a texture onto the
    runtime `LabMaterial` (a JSON reference whose image did not bind is always `false`)
  - `status` (string): `unassigned`, `bound`, `missing`, `unsupported`, or `failed`
  - `size` (`[width, height]` or `null`): decoded dimensions of the bound runtime texture (`null`
    whenever `bound` is `false`)
  - `image` (integer or `null`): glTF image index referenced in JSON
  - `used` (bool): whether any visible kept part draws with this material
  - `reason` (string or `null`): lowercase ASCII failure reason when `requested` is `true` and
    `bound` is `false`: `image_missing`, `unsupported_image_format` (e.g. 16-bit image skipped by
    the 8-bit viewer loader), `invalid_image_data`, `occlusion_size_mismatch`, `orm_pack_failed`,
    `base_color_fallback` (the material fell back to neutral grey after a base-color load failure),
    `material_unused`, or `not_bound`.

### Errors

Errors carry `data.reason` (lowercase ASCII letters, digits and `_`):

| reason | when |
|---|---|
| `model_load_failed` | the file is missing or not a glTF/GLB, or the loader refuses it (see [Model nodes](model-nodes.md)) |
| `node_not_in_scene` | a placement's `node` is not a node of the default scene |
| `node_has_no_geometry` | the node draws nothing: an empty, a socket, a collision hull, or a mesh the `lod` filter left out |
| `part_not_in_node` | a placement's `part` is past the node's last part |
| `placement_invalid` | a placement is not an object, lacks `node`, has an unknown field, a list of the wrong length, a non-finite number, a `tint` or `alpha` outside 0 to 1, an unknown `space`, or `space: node` on a node whose transform has no inverse |
| `preview_render_failed` | the off-screen render failed |
| `debug_view_unsupported` | `debug_view` names an unknown mode or a world-only mode not supported on the model stage |

A missing `path`, or a `lod`, `yaw`, `pitch`, `pad`, `width`, `height`, `tile_m`, `target_px_per_m`,
`tolerance`, `debug_view`, or `placements` of the wrong type, is an `invalid_params` error naming the
parameter.

## Rust: `render_placed_part_overrides`

The method is a thin wrapper over `regia_editor::asset_viewer::render_placed_part_overrides`:

<!-- ignore-reason: needs a live `RenderDevice` and the caller's loaded parts (`body`, `hood`, `wheel`, `bounds`) -->
```rust,ignore
use regia_editor::asset_viewer::{PlacedPart, render_placed_part_overrides};
use regia_editor::preview_scene::PreviewContext;
use regia_render::RenderOverride;

let parts = [
    PlacedPart::new(&body, glam::Mat4::IDENTITY),
    // Lifted and turned:
    PlacedPart::new(&hood, glam::Mat4::from_translation(glam::Vec3::Y) * glam::Mat4::from_rotation_x(-0.8)),
    // Selected: tinted red, geometry and material shared with every other call.
    PlacedPart::new(&wheel, glam::Mat4::IDENTITY).with_override(RenderOverride::tinted([1.0, 0.25, 0.25, 1.0])),
];
let image = render_placed_part_overrides(&device, &parts, bounds, yaw, pitch, [640, 480], &PreviewContext::default());
```

- `PlacedPart { part, model, over }` is one part with its model matrix and its
  `regia_render::RenderOverride`. The default override is none; an identity override draws the
  part exactly as a plain placement does.
- Part `i` of the slice is drawn as object `placed_part_object_key(i)`, which is
  `PLACED_PART_OBJECT_KEY_BASE + i`. A part keeps its key from call to call while the slice order
  is the same, and the range is clear of the preview scene's floor, grid and backdrop keys. Keep
  the slice order stable to keep an override attached to the same part.
- Every call installs this call's override table for the draw and clears the renderer's override
  table before returning, so an override never outlives the call that set it and never reaches the
  next model drawn on the stage (even on a caller-owned `FrameRenderer`). Switching a tint off is
  passing the part without one.
- The override rides the instance, not the material: the part's mesh and material `Arc`s are not
  cloned or replaced, so the stage keeps their GPU buffers and textures resident. A tint, a matrix
  change or a switch back creates no buffer, bind group or pipeline once the stage is warm. A
  ghost or x-ray moves the part to the blend pass, which may build that pass's pipeline once.
- `render_placed_part_overrides_with` takes the `regia_render::FrameRenderer` to draw on, for a
  host that keeps its own stage and reads its counters (`cache_stats`).
- `render_model_debug`, `render_placed_part_overrides_debug`, and
  `render_placed_part_overrides_debug_with` take a `regia_render::DebugViewMode` (checked by
  `is_stage_debug_view_supported`). `DebugViewMode::Lit` is byte-identical to the default lit
  preview and leaves the renderer's `LightsViews`, image-light view and gizmos as the caller set
  them. Every non-lit mode replaces them for its render and then resets them to the lit defaults
  (default `LightsViews`, lit image-light view, no gizmos), also when the render unwinds, so debug
  state never leaks across calls; a host that keeps its own views or gizmos on a caller-owned
  renderer sets them again after a non-lit call. The UV checker, texel density and material id
  twins stay resident across calls while their source mesh lives: orbiting in one mode uploads no
  geometry.
- `regia_editor::mesh_source::load_gltf_model_with_report` and `LoadedModelNodes::loaded_maps`
  return the same `&[LoadedMapReport]` rows that `editor.model_preview` exposes as `loaded_maps`.
- `render_placed_parts_scene`, `render_placed_parts` and `render_model` are unchanged and draw
  with no override in `DebugViewMode::Lit`.
