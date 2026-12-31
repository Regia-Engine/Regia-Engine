# Marking rigid zones for dents

<!-- index: _DEFORM -->
<!-- index: Dent weights -->
<!-- index: deform_weight_invalid -->

A vehicle, door or crate can take dents at run time, but some of it should never bend: a wheel hub, a
hinge, a glass pane, a bolted plate. Paint those parts with a per-vertex **deform weight** in your DCC
tool and export it with the glTF file. The cook keeps the weight through every step and every LOD, and
the dent system scales each vertex's dent by it.

## The convention

| What | Value |
|---|---|
| glTF attribute name | `_DEFORM` (a custom attribute; glTF requires the leading underscore) |
| Accessor type | `SCALAR` |
| Component type | `FLOAT`, or `UNSIGNED_BYTE` / `UNSIGNED_SHORT` with `normalized: true` |
| Range | `0` = rigid (never dents), `1` = free (dents fully), values between scale the dent depth |
| No attribute | No channel stored; the runtime treats the whole mesh as free (`1`) |

Do not put the weight in `COLOR_0`. Its RGB is the vertex color and its alpha is the optional baked
ambient occlusion (ADR-1512), so the cook never reads a dent weight from it.

## Exporting from Blender

1. Add a **Float** attribute on the **Point** (vertex) domain named `_DEFORM` (Object Data properties →
   Attributes → +). Paint it, or fill it from a vertex group with a Geometry Nodes *Store Named
   Attribute* node (Float, Point). `0` marks rigid vertices and `1` free ones.
2. In the glTF 2.0 exporter, open the mesh data options and enable **Attributes**, which exports custom
   attributes whose names start with an underscore.
3. Export and cook as usual.

A **Color** attribute exports with four components and the cook refuses it (`deform_weight_invalid:
_DEFORM: type Vec4, want SCALAR`). Store the value as a Float attribute instead.

## What the cook does with it

- **Quantized to 8 bits.** Each weight is stored as one byte per vertex, `round(weight × 255)`, in the
  cooked mesh's `deform_weights` block (cooked mesh format v4, ADR-15400).
- **Never averaged.** Vertices are never merged by value, so two vertices at the same position with
  different weights keep their own weights (a rigid edge stays sharp).
- **Kept in every LOD.** The generated LODs index the same vertices, so they read the same weights. The
  simplifier treats the weight as a heavily weighted attribute and locks the vertices of every triangle
  that joins a rigid vertex (`0`) to a non-rigid one, so simplification cannot pull free area into a
  rigid zone.
- **Kept in paks.** Compact and GPU-ready pak entries carry the block (GPU-ready mesh layout v4).
- **Meshlets share it.** Meshlet clusters index the cooked mesh's own vertices, so they read the same
  weights.
- **Not on generated stand-ins.** HLOD proxies and terrain mesh layers are new geometry built by the
  cook; they store no channel. A proxy is a distant draw-only stand-in and is not a dent
  target. A destructible (fracture) source with `_DEFORM` is refused with `fracture_deform_unsupported`,
  because the cut faces of its chunks have no source vertex to take a weight from.

Values outside `0..1` are clamped, with one import warning per mesh: `_DEFORM: N value(s) outside
0..1 were clamped`.

## Errors

| Code | Cause |
|---|---|
| `deform_weight_invalid` | The `_DEFORM` accessor is not `SCALAR`, is an integer type without `normalized: true`, has a different count from the primitive's vertices, or holds a NaN. The message names which. |
| `fracture_deform_unsupported` | A destructible mesh (one with fracture settings) carries `_DEFORM`. Remove the attribute from that mesh. |

## Checking the result

The import report lists rigid, partial and free vertex counts per mesh (`GltfImportResult::mesh_deform`).
From a running game, `assets.load` answers each mesh's `deform_weights` per LOD:

```json
assets.load { "asset": "assets/props/door.glb#mesh" }
  → { "mesh": { "deform_weights": [ { "lod": 0, "present": true, "rigid": 412, "partial": 36, "free": 980 } ] } }
```

`present: false` means the cook found no `_DEFORM` attribute. In code, `CookedMesh::deform_weights(lod)`
returns the bytes (or `None`), `GpuMeshView::deform_weights()` does the same for a GPU-ready pak
entry, and `load_mesh_bytes(..).deform_weights` holds one byte per vertex (empty when absent) for
either form. See [Assets (agents)](../agents/assets.md).
