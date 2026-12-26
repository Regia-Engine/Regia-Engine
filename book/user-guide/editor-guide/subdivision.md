# Subdivision and creases

Open a polygon-modeling document and find **Subdivision** in the modeling viewport's
toolbar. Enable it to display the limit-surface preview. Set **Level** from 1 to 4:
higher levels add more quads and give a finer silhouette. The editable cage and its
selection overlay remain available over the preview.

Select control edges, enter **Crease** sharpness and click **Set selected crease**.
Use zero for a smooth edge, one or two for a crease that softens after one or two
subdivision steps, a fraction for a partial transition, or **Infinite** for a crease
that stays sharp. Vertex selection can set explicit corner sharpness with the same
button. Undo and redo apply to modifier settings and crease assignments.

**Pin boundary corners** holds corners incident on only one control face; other open
boundaries follow a cubic curve. **Smooth UV interiors** smooths the interiors of UV
charts while keeping their boundaries linear. The default UV mode interpolates each
face linearly. UV seams and material slots are preserved.

The modifier and creases last for this session and reset after a cage edit. Saving a
modeling document or exporting GLB writes the authored cage. These actions do not bake
the preview. A triangle pair is treated as a quad only when EditMesh recognizes a
coplanar same-material pair sharing its longest edge. Keep the cage simple and use low
levels when editing a dense mesh; preview evaluation runs synchronously.

The [agent subdivision guide](../../agents/subdivision.md) describes automated crease
editing and retrieving limit positions, normals and geometric tangent frames.
