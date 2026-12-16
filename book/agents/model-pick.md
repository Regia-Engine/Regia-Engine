# Model pick: which part is under a pixel of the viewer stage

A downstream model viewer selects a part by clicking it in the image [Model preview](model-preview.md)
draws. `editor.model_pick` answers which node part is under a pixel of that image, and where:
it uses the camera and image size the stage renders with, and the placements the preview applies.
It runs on the CPU. It does not render, and it builds no entity world for the geometry: the
loaded parts are cast directly.

## `editor.model_pick`

Read-only. It takes the same parameters as `editor.model_preview` and a pixel:

- `path` (string, required): project-relative `.glb`/`.gltf`.
- `x`, `y` (integers, required): the pixel, counted from the image's top left (0 to `width - 1`
  and 0 to `height - 1`). The ray goes through the pixel's center.
- `faces` (string): `drawn` (default) hits what the stage draws: front faces, and both faces of a
  double-sided material. `front` hits front faces only. `both` hits either face.
- `placements`, `lod`, `yaw`, `pitch`, `pad`, `width`, `height`: as `editor.model_preview`, with
  the same defaults. Pass the values you rendered with and the pick sees each part where the image
  shows it. A `width` or `height` of 0 is refused (`empty_pane`); other sizes are clamped to
  16 to 2048 as the preview clamps them.

```json
{ "method": "editor.model_pick",
  "params": { "path": "models/rover.glb", "pad": 1.0, "width": 640, "height": 480, "x": 212, "y": 301,
    "placements": [ { "node": 4, "translate": [0, 0.8, 0] } ] } }
```

Returns `{ path, width, height, pixel, faces, hit }`, where `width` and `height` are the image
size after clamping. When `hit` is true it adds:

| key | meaning |
|---|---|
| `object_key` | the part's key on the stage, the same `object_key` `editor.model_preview` lists for it |
| `slot` | the part's index in stage order (`objects[]` of `editor.model_preview`) |
| `node` | the glTF node index. Two nodes with the same name are still told apart |
| `node_name`, `name_path` | the node's display name and its path of names from the root, as `editor.model_nodes` lists them |
| `part` | the part ordinal in that node |
| `material` | the part's material name |
| `placed` | a placement named the part |
| `triangle`, `indices` | the triangle index in the part's index list and its three vertex indices |
| `barycentric` | the vertex weights at the hit |
| `position` | the hit point in the stage frame (model space after the placement) |
| `normal` | the unit normal of the triangle's drawn front side, after the placement (inverse transpose, so a nonuniform scale keeps it perpendicular to the surface) |
| `smooth_normal` | the interpolated vertex normal, on the side of `normal` |
| `distance` | metres from the camera eye to the hit |
| `depth` | metres from the eye along the view axis |
| `front_face` | the ray hit the front side |

The nearest hit wins across all parts, so a part in front hides the parts behind it as it does in
the image. Geometry nearer than the near plane or farther than the far plane is not drawn, so it
is not hit either. A triangle with no area is skipped. So is a part whose placement collapses it
(a zero scale). A miss answers `hit: false` with no hit keys.

Ghost, x-ray and tint overrides do not change what is picked: a ghosted part is still hit where
its triangles are. Materials are cast as solid geometry, so an alpha-masked or cut-out texel is hit
like an opaque one. Only the parts are cast: the backdrop and the preview floor
(`settings.floor` of a host's `PreviewContext`) are never hit and never hide a part.

### Mirrored placements

The stage culls back faces as authored, without flipping the winding for a mirrored matrix. A
placement with a negative scale (an odd number of negative axes) reverses each triangle's winding
on screen: the stage shows a closed part's inside, and a single-sided panel facing the camera
disappears. `faces: drawn` hits what is shown, the inside of the far wall. `front_face` and `normal`
describe the triangle as it is wound after the mirror, so a hit on a drawn face has
`front_face: true` and a normal toward the camera. A node that is mirrored in the file is different: the loader rewinds its triangles, so it
draws and picks like any other node.

### Skinned meshes

The stage draws every part rigid, in its bind pose. The pick casts the same rigid geometry, so it
matches the image for skinned meshes too. A `joints` parameter (a pose palette) is refused with
`skinned_pose_unsupported` rather than picking a pose the stage does not draw.

### Errors

Errors carry `data.reason` (lowercase ASCII letters and `_`):

| reason | when |
|---|---|
| `model_load_failed` | the file is missing or not a glTF/GLB, or the loader refuses it |
| `node_not_in_scene`, `node_has_no_geometry`, `part_not_in_node`, `placement_invalid` | a placement is refused, as in [Model preview](model-preview.md#errors) |
| `empty_pane` | `width` or `height` is 0 |
| `outside_image` | `x` or `y` is past the image's last column or row |
| `pixel_invalid` | `x` or `y` is missing, negative or not a whole number |
| `view_invalid` | the bounds or the orbit cannot frame a camera (a non-finite number) |
| `faces_invalid` | `faces` is not `drawn`, `front` or `both` |
| `skinned_pose_unsupported` | a `joints` palette was passed |

A missing `path`, or a `lod`, `yaw`, `pitch`, `pad`, `width`, `height` or `placements` of the
wrong type, is an `invalid_params` error naming the parameter. Unlike `editor.model_preview`, which
draws at the default size when `width` or `height` is not a whole number, the pick refuses it:
answering at a size the caller did not ask for would put the pixel somewhere else.

## Rust: `ModelStage`

The method wraps `regia_editor::model_pick::ModelStage`, which a host with its own parts can use
directly:

<!-- ignore-reason: `regia_editor` is not a dependency of the book's snippet crate; `bounds`, `body` and `wheel` come from the host's loaded model -->
```rust,ignore
use regia_editor::asset_viewer::PlacedPart;
use regia_editor::model_pick::{FacePolicy, ModelStage};
use regia_editor::preview_scene::PreviewContext;

let scene = PreviewContext::default();
let stage = ModelStage::new(bounds, yaw, pitch, [640, 480], &scene)?;
let parts = [PlacedPart::new(&body, glam::Mat4::IDENTITY), PlacedPart::new(&wheel, wheel_matrix)];
if let Some(hit) = stage.pick(&parts, [212, 301], FacePolicy::Drawn)? {
    println!("part {} key {:#x} at {:?}", hit.part, hit.object_key, hit.position);
}
```

- `ModelStage::new` takes the same bounds, yaw, pitch, pane size and `PreviewContext` as
  `render_placed_part_overrides`. `camera()` is the stage's `OrbitCamera::framing`, `image_size()`
  is the size it renders (at least 16 pixels a side), and `view_camera()` is the same camera as a
  `ViewCamera` for projecting overlays.
- With the turntable running (`settings.auto_rotate` and a nonzero `spin.angle`), every part is
  drawn and picked under `turntable()`. `part_model(&placed)` is the matrix a part is drawn with.
- `pick(&parts, pixel, faces)` casts the ray through the pixel's center. Part `i` of the slice is
  `hit.part == i` and `hit.object_key == placed_part_object_key(i)`, the key the stage draws it
  under. `pixel_ray(at)` gives the ray for any image position. `pick_ray(&parts, origin, dir,
  faces)` casts a ray of your own.
- `project(point)` maps a world point back to image pixels. A hit projects into the pixel it was
  picked from.
