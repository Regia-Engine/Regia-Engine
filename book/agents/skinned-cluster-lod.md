# Skinned mesh LOD

A mesh with a `MeshLodChain` of two or more levels picks a level from its projected size
(ADR-208). As of ADR-10461 a skinned mesh does too. The draw keeps the joint palette and
the object key. The hysteresis cell is keyed by the dominant joint, so a later change of
that joint starts a fresh switch instead of fading from the previous bone's level.

The dominant joint is the influence with the greatest total weight. Each vertex votes
with its heaviest finite weight; two equal weights on one vertex keep the lowest slot.
Two joints with the same total keep the lower index. A mesh with no positive weight uses
joint 0.

An unskinned mesh, one with no skin palette and an empty joint list, selects exactly as
it did before. A chain of one level, a mesh with no chain, and `DisableMeshLod` are
unchanged. A skinned chain is not handed to the visibility buffer's cluster cut; that
cut stays on rigid meshes.

`render.cluster_lod` still builds far levels for rigid meshes only. A skinned or morphing
piece is refused with `cluster_lod_deforming`. A host that attaches a chain itself gets
the selection above. Cook-time storage of a far vertex range is not part of this change.

## Methods

No new method and no new error code.

- `render.mesh_lod` still reports the switch distances for a radius and a list of screen
  sizes. A skinned chain uses those same distances.
- `render.cluster_lod` is unchanged, including `cluster_lod_deforming`.
