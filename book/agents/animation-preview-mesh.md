# Skinned animation previews

The Clip, Montage, Anim Graph, and Retarget editors show the character's
deformation in their preview. Select a blend-space node to inspect its blended
pose in the graph's viewport. Retarget shows the source and target side by
side. Toggle **Bones** to see the joints over the mesh. Focus the viewport and
use the arrow keys to orbit or plus and minus to zoom. Drag and scroll perform
the same operations with a pointer.

Enter a compatible `.glb` or `.gltf` path and select **Use mesh**. The rig and mesh
must have matching joint names, parent relationships, and bind transforms. A
choice follows its skeleton across views in the current project for the session. Select **Use rig
mesh** to restore the default. A rig without drawable geometry shows its bones.

## Agent control

`editor.anim_preview_mesh { view, path?, bones? }` changes the same view state
as the controls. Use `agent.guide { topic: "animation-preview-mesh" }` in a live
session.

- `view` is `graph`, `clip`, `blend_space`, `montage`, `retarget_source`,
  `retarget_target`, or `video_capture`.
- `path` queues a compatible skinned asset under the project's assets directory.
  An empty string restores the rig mesh. Omitting it reads the current choice.
- `bones` sets the overlay for the specified viewport. Omit it to keep the
  current value.

The result is `{ mesh, bones, loading, error }`. `mesh` is the last accepted
path or `"rig"` for the default. Poll with `view` while `loading` is true. On a
load failure, `error` describes the asset problem and the accepted choice stays
in effect. The joint overlay is independent of the chosen asset.

`anim_preview_no_rig` means the view needs an open rig. Set the rig via
`editor.anim_rig`, `editor.montage_panel_preview`, or `editor.retarget_open`,
depending on the view. `path_outside_project` indicates a path outside the
allowed locations.

Use `editor.capture_panel { panel, width?, height? }` to capture the open
preview. Set `panel` to `anim_graph`, `anim_clip`, `anim_montage`, or
`anim_retarget`. Capture `anim_graph` with a blend-space node selected to see
its blended pose. The response contains the PNG as `png_base64`.

## Morph targets

When the previewed mesh has morph targets (blend shapes), the preview controls
show a **Morph targets** list with one slider per target, from 0 to 1. Moving a
slider deforms the preview at once, on top of the current pose. **Reset morph
weights** sets every slider back to 0. Each view keeps its own weights. The weights
are preview state: they are not saved and do not go on the undo stack. Long
lists scroll, and every slider is reachable with Tab and adjustable with the
arrow keys.

`editor.anim_preview_morphs { view, weights?, reset? }` reads or sets the same
weights.

- `view` takes the same values as `editor.anim_preview_mesh`.
- `weights` is an object of target names to numbers from 0 to 1, for example
  `{ "smile": 0.5 }`. A weight of 0 clears that target. Targets you do not name
  keep their weights.
- `reset: true` sets every weight to 0 before `weights` applies.

The result is `{ mesh_ready, targets: [{ name, weight }] }`. `targets` lists every
morph target of the preview mesh, in the order the sliders show them. Until the
mesh has loaded, `mesh_ready` is false and `targets` is empty.

Errors (`data.code`):

- `anim_preview_no_rig`: the view needs an open rig, as above.
- `anim_preview_no_mesh`: `weights` was given before the view had a mesh. Open
  the view's panel and poll `editor.anim_preview_mesh` until `loading` is false.
- `anim_preview_morph_unknown`: a name in `weights` is not a morph target of the
  preview mesh. Call with `view` alone to list the targets.
- `F0002`: a weight outside 0 to 1, `weights` that is not an object, or `reset` that is not a bool.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.anim_preview_mesh {"view": "<view>"}
editor.anim_preview_morphs {"view": "<view>"}
```
