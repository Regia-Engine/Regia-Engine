# The Bake panel

<!-- index: Bake panel -->
<!-- index: Baked GI -->
<!-- index: FGIV -->

The **Bake** tab (bottom dock, next to Kit) bakes indirect light for one or more parts of the level into a `.fgiv`
volume. You place boxes, choose a quality and press **Bake**. This is the same bake as `regia bake-gi`
([Baking GI from meshes](../agents/baked-gi-bake.md)); the panel writes the description for you.

## Place the volume

- **Boxes** lists every box with its probe count. Pick a box to edit it. **Add box** adds one of the same size beside
  the selected box; **Remove box** removes the selected box (the last box stays). All boxes bake into one volume, each
  with its own spacing, so a large level can have a coarse box over the ground and a fine one in each room.
- **Center** and **Size** are the selected world-space box, in metres. The green wireframes in the viewport are the
  boxes; the darker lines on the selected box's floor are its probes. The gizmo shows while the viewport's Bounds
  overlay is on, and **Show the volume in the viewport** switches it off.
- **Probe spacing** is the distance between the selected box's probes. Smaller spacing means more probes and a longer
  bake. The line under the fields shows the probe count; it turns red when a box is refused (a non-positive size or one
  over 100,000 m on an axis) or the boxes together hold more than 4,194,304 probes. Spacing runs from 0.05 m to 64 m.
- **Fit to selection** wraps the selected box around the selected entities with a 2 m margin.
- **Boxes from level** replaces the list with one box around each group of static meshes in the level, at the selected
  box's probe spacing: meshes whose 2 m margins touch share a box. If the boxes would hold more than 262,144 probes, the
  spacing grows until they fit. The boxes are ordinary ones: edit, add and remove them afterwards. The same placement as
  `layout.auto_bricks` in a `.bake.ron`.
- **Save boxes** writes the boxes to the level's description without baking. **Not saved** shows while the list differs
  from it. **Dry run** and **Bake** save them too.

The boxes belong to the level: opening the level again, or another level, shows that level's saved boxes. Boxes you
changed and did not save are kept until the editor closes.

## Choose a quality

**Draft** (64 rays, 2 samples, 3 bounces) is a quick look. **Normal** (128, 8, 6) is a working bake. **High** (256,
16, 8) is a final bake. **Advanced** shows the raw counts, the seed and the filter, and an option to name the volume
in the level when the bake succeeds.

## Bake

- **Dry run** checks the description and the layout. It needs no GPU and writes no volume.
- **Bake** runs the baker on the first GPU adapter. The bar shows the stage and the probes done. **Cancel** stops it
  at once; nothing is written.

The bake traces the level's static meshes as occluders. Mark a mesh entity `GiMobility::Static` (Inspector) to
include it; dynamic and built-in meshes are skipped. The sun is the directional light the frame uses as its sun
(the lowest-entity visible one); up to three more visible directional lights bake as extra suns, as the frame draws
them (the description is then `.bake.ron` v3).

The panel writes `bake/<level>.editor.bake.ron` in the project (outside `assets/`, so it is not shipped), with one
detail brick for each box, and the volume to `assets/maps/<level>.fgiv`. When the bake is done the panel shows the
file. To use it, name it in the level settings (`look.baked_gi`) or tick **Name the volume in the level when done** and
save the level ([Baked GI from the level](../agents/baked-gi-maps.md)).

## Limits

- The editor runs the `regia` program next to it, else `regia` on the `PATH` (`cargo build -p regia_cli`); without
  it the panel reports `bake_spawn_failed`.
- One bake runs at a time. Closing the editor stops it.
- The panel has no interior shells and no terrain layers. Write those in a `.bake.ron` by hand.
- **Boxes from level** needs every static mesh loaded, and leaves the list alone while one is missing. A rotated model made
  of several parts can get a slightly larger box than `layout.auto_bricks` gives it.
- Opening a level brings back its boxes, not the quality settings or the seed of the saved description.
- A description the panel cannot read, or one without a box, is reported and never replaced: repair, rename or delete
  the file.
- A box has number fields but no drag handles in the viewport yet.
- An agent can do all of this: [Baking from the editor](../agents/baked-gi-editor.md).

The volume is a probe bake (`regia_pt` writes it; the panel shells out to `regia bake-gi`). It is
not a lightmap. A lightmap is a per-texel `.flmap` from `regia bake-lightmaps`, named in
`look.lightmap`. The path tracer that produces both is an offline tool. It does not draw the
game frame. How the two sit next to live probes is in
[Light a level](../how-to/picture/light-a-level.md).

## Mesh maps

The **Mesh maps** tab (bottom dock, next to the terrain tools) bakes a tangent-space normal
map, ambient occlusion, curvature, thickness, position, material id, vertex color, a
bent normal and a height map from a high mesh onto a low mesh. Type the low and high OBJ paths, pick the
maps and the resolution, and press **Bake**. **Cancel** stops the job. The textures and a
`.meshbake.ron` sidecar land in the output directory when one is set. The runtime does not
read that sidecar. An agent can do the same bake:
[Mesh map bake](../agents/mesh-map-bake.md).

Three checkboxes help with common baking faults:

- **Match parts by name** stops parts that touch from baking into each other. Name the
  parts alike in both files, with `_low` and `_high` at the end: `bolt_low` only receives
  detail from `bolt_high`.
- **Averaged rays** close the gaps that appear along hard edges.
- **Straighten skewed details** corrects details that averaged rays slant. It needs
  averaged rays.

A height map stores the distance between the two surfaces. The range that black and white
stand for is written to the sidecar.

The panel bakes up to 4096 texels. To bake many meshes, or up to 8192 texels, write a batch
manifest and run `regia bake-mesh-maps bake.json`. The agent page above describes the
manifest.
