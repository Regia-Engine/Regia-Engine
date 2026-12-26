# Persistent draws

A plain rigid draw whose mesh, material and override did not change patches its prepared record in
place from the last frame. The model matrix and the frustum test are updated in place. Only a draw
that is new, reordered, or whose mesh, material or packed override changed, is prepared again. The
opaque, blend and shadow index lists are kept in place when every draw in the main view reuses its
record with unchanged visibility (ADR-16440).

## What is kept

The record is patched in place for a stable rigid opaque draw: no joints, no LOD cross-fade, no
surface graph, no transmission, no hair, no thin film, no subsurface, no sky layer, and no dynamic
material image. The whole frame prepares on the full path when any mask decal, lightmap, or scalar
overlay is active. A packed override (tint, added emissive, x-ray or forced blend) is prepared on
the full path every frame. It still shares the material, so it stays in the shared batch.

A kept draw still checks the mesh cache and the material cache (through the settled pass or the
per-frame visit memo). A content revision and a change to the packed material parameters are
uploaded. The model is not part of the slot check: a unit that only moved is patched in place, and
its object uniform is uploaded when the matrix changed.

The index lists (opaque, blend, shadow) are kept in place on the main view when every draw reuses
its prepared record with unchanged visibility, visibility-buffer membership and source index,
masked occlusion culling is off, and the previous main view had no blended or sky draws. The model
is not part of that check. A texture view builds its own lists and does not replace or reset the
main view's upload counters or reuse report.

## Per-instance override

<!-- ignore-reason: the draw list, mesh and material are the host's -->
```rust,ignore
list.submit(
    key,
    KeyedDraw::new(mesh, material, model).with_override(DrawInstanceOverride {
        tint: Some([1.0, 0.8, 0.6, 1.0]),
        emissive_scale: 2.0,
        ..DrawInstanceOverride::default()
    }),
);
```

`with_override` does not clone the material. Tint is copied into the existing override lanes. An
emissive scale above 1 adds `(scale - 1) * material.emissive * material.emissive_intensity`,
clamped to 0–1 per channel, on top of the material's own emissive. A scale of 1 adds nothing. A
scale below 1 cannot dim the shared emissive. Roughness and metallic are stored for the host.
They do not split the batch, they are not packed into the object block, and they are not shaded.
Changing only those two does not dirty the GPU draw.

`render.draw_list` reports `overrides`: how many items have an override set. A scale of 1 with no
tint and no roughness or metallic is unset. No new error code. A bad `limit` is still `F0002`.

## Vertex-only mesh update

`note_mesh_vertices_changed` tells the cache that the vertices changed and the index list did not.
On the next draw, when the vertex and index byte sizes match and the stored index fingerprint
matches, only the vertex buffer is written. The index buffer, its range and an already uploaded
second UV set stay. The mesh generation still advances, and cluster and skin state built from the
old triangles is dropped, because the positions changed.

`note_mesh_content_changed` is the call for any other in-place edit, including a new second UV
set. It writes both buffers and drops the second UV set. A stored fingerprint of 0 means the
index list was not recorded, so the next rewrite writes the index buffer too. The fingerprint is
the BLAKE3 of the index bytes (`index_list_fingerprint`). Calling the vertex API and then changing
the index list misses the fingerprint and takes the full rewrite.

## `render.stats`

The existing method grows two objects. No new error code (`F0003` is still the only one, when no
renderer is installed). A texture view does not reset these counters and does not add to them.
`mesh_cache.uploads` is still the upload count, not these bytes.

```json
{
  "uploads": {
    "instance": { "bytes": 0, "ms": 0.0 },
    "mesh": { "bytes": 0, "ms": 0.0 },
    "uniform": { "bytes": 0, "ms": 0.0 }
  },
  "persist": { "kept": 0, "reprepared": 0, "lists_reused": false }
}
```

- `uploads.instance` is the instance-list bytes queued for the last main view, and the CPU time to
  pack them. `bytes` is 0 when the lists were unchanged.
- `uploads.mesh` is the vertex and index bytes written, and the CPU time in those writes.
- `uploads.uniform` is the object-uniform bytes queued (changed blocks, plus cull-miss writes)
  and the CPU time to compare and queue them.
- `persist.kept` is how many plain draws were patched from last frame's record.
- `persist.reprepared` is how many plain draws were prepared again.
- `persist.lists_reused` is true when the opaque, blend and shadow index lists were copied.

Milliseconds are the nanosecond counters divided by 1,000,000.

## Example calls

```json
render.stats
render.draw_list { "limit": 64 }
```
