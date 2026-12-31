# View model

A view model is a mesh drawn after the opaque and transparent world: a weapon, hands, or a
cockpit piece that must stay visible when it sits inside world geometry. Tag the entity with
`ViewModel` (`layer`, `cast_shadows`). The pass uses `ViewModelSettings` on the world.

`ui.view_models` is a different feature. It does not draw this pass and it does not read
`ViewModel`.

## Draw

The overlay runs after the world color pass and the outdoor pass, into the same color
target the world just wrote. Its depth buffer is cleared for this pass. The world depth is
left as the later passes left it, so a view-model triangle cannot intersect a wall.

The vertical field of view and the near plane are the view model's. The world view matrix,
far plane, and aspect stay the world's. Exposure, the post stack, and the world sun are the
same uniforms the world pass used, including the world's shadow maps. `cast_shadows` defaults
to false: the view model does not cast into the world unless the component says so. A casting
copy is shadow-only (it is left out of the world color pass).

Motion vectors use the matrices that projected this pass. A camera turn does not drag the
view model along the wall behind it. The first frame, and a frame the camera-cut detector
marks, has no view-model history.

## What a path skips

- A multisampled frame does not draw the overlay.
- A frame that built no forward color pipeline does not draw it. The deferred world stays
  on the visibility buffer; the overlay is a forward pass on the opaque back-face pipeline.
- Temporal AA off, or a frame with no velocity target, still draws the color. It does not
  write view-model motion.
- Skinned, double-sided, and masked view models draw with that same rigid opaque pipeline
  in this version. The index list is `CpuMesh::indices`.
- The previous view-projection is one value for the renderer. The last view of a frame is
  the one the next frame reads.

An empty batch records no pass and does not allocate the overlay uniform.

## `render.view_model`

Permission: `edit_scene`. Mutating. Tool name: `render_view_model`.

A call with no `fov`, `near`, or `enabled_layers` (an empty object, a non-object, or an
object of other keys) reads the settings. Absent on the world, the read is the default:
vertical field of view π/4, near 0.05 m, `enabled_layers` 1 (layer 0 draws).

A call with any of those keys writes only the keys that are present and returns
`{before, after}`. Every present key is checked before anything is written.

| Field | Rule |
|---|---|
| `fov` | Finite radians in (0, π). |
| `near` | Finite meters, greater than 0. A finite value that does not fit in `f32` is stored as `f32::MAX`. |
| `enabled_layers` | Integer 0..=1024. Layer `n` draws when `n < enabled_layers`. 0 draws none. |

### Examples

Read the current settings:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "render.view_model",
  "params": {}
}
```

Set the vertical field of view, near plane, and enabled layer count:

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "render.view_model",
  "params": {
    "fov": 0.9,
    "near": 0.03,
    "enabled_layers": 2
  }
}
```

### Errors

| Code | When |
|---|---|
| `view_model_fov` | `fov` is present and is not a finite number in (0, π). |
| `view_model_near` | `near` is present and is not a finite number greater than 0. |
| `view_model_layers` | `enabled_layers` is present and is not an integer from 0 to 1024. |

Each error carries `hint`.

## Entity inspection

`scene.get_entity` lists `ViewModel` once render types are registered. The fields are
`layer` and `cast_shadows`.
