# `MeshPaint` component, format version 1

The vertex paint of one placed mesh, stored inside `.level.ron` / `.prefab.ron` files like any reflected
component (`regia_render::mesh_paint::MeshPaint`, a pinned type path; registry name `mesh-paint`). Use:
[`book/agents/mesh-paint.md`](../../book/agents/mesh-paint.md). Design: ADR-16676.

```ron
"regia_render::mesh_paint::MeshPaint": (
    format_version: 1,
    parts: [
        (
            vertex_count: 3,
            colors: [4278190335, 4278190335, 4294967295],
            bounds_min: (0.0, 0.0, 0.0),
            bounds_max: (1.0, 1.0, 0.0),
            samples: [0, 65535, 4294901760],
        ),
    ],
),
```

- `parts`: one layer per drawn part, in the part order of the resolved source model. An empty layer leaves its
  part unpainted; missing trailing layers do the same.
- `vertex_count`: the vertex count of the mesh the layer was painted on. `colors` has this many entries, or none.
- `colors`: one linear RGBA8 color per vertex, packed with red in the lowest byte and alpha in the highest.
- `bounds_min`, `bounds_max`: bounds of the painted vertices in the mesh's own space.
- `samples`: one 64-bit value per vertex. Bits 0-15, 16-31 and 32-47 hold x, y and z on a 16-bit grid over the
  bounds. Bits 48-55 and 56-63 hold the octahedral normal as two signed bytes scaled by 127.

**Matching.** When the drawn mesh's samples equal a layer's, colors apply by index. Otherwise each vertex takes the
color of the painted vertex at its position with the closest normal, or a blend of the nearest ones when none is
there. A cooked model turned 180° about Y is matched through that turn. A layer that fits no drawn part is stale:
it stays in the component and is not drawn. A layer without `samples` fits a mesh by vertex count alone.

**Versioning** (`docs/specs/12-assets.md` § 4a): a component without `format_version` is version 0, saved before the
bounds and samples existed. It reads as before, and keeps matching by vertex count until the editor next resolves the
mesh it was painted on and adds the samples. A version above `MESH_PAINT_FORMAT_VERSION` is kept, reported and not
drawn. The reflected field list is hashed by `cargo xtask check-formats` (entry `mesh-paint`);
`mesh_paint_migration_sources()` is `[0]`. `regia upgrade-project` lists the components inside each scene file and
`--write` rewrites them at version 1 with their colors unchanged. Fuzz target: `mesh-paint`.
