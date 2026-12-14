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

- `view` is `graph`, `clip`, `blend_space`, `montage`, `retarget_source`, or
  `retarget_target`.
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

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.anim_preview_mesh {"view": "<view>"}
```
