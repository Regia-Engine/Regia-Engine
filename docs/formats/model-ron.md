# `.model.ron` — modeling document (format v2)

Loader: `regia_asset_pipeline::modeling_document::ModelingDocumentFile::from_ron`. Canonical
writer: `ModelingDocumentFile::to_ron` (pretty RON, LF line ends; an unchanged document re-saves
byte for byte and every `f32` survives to the bit, including `-0.0` and subnormals). Registry name
`modeling-document`, spec 127 (ADR-10315, ADR-10789, ADR-14893).

A modeling document is the saved state of the editor's polygon-modeling document (spec 127 § 6):
the triangle mesh being edited, where it came from (its seed) and the `.glb` it last exported to.
It is an authoring file (`assets/models/column.model.ron`); nothing reads it in a shipping game,
and the cook never reads it: the exported `.glb` is the mesh the pipeline cooks (spec 127 § 10).
Selection, undo history and construction history are **not** saved (spec 127 § 4 and § 12; owner
question Q1): re-opening a document gives the mesh, not the operations that built it.

Frozen like every content format (`docs/specs/12-assets.md` § 4a): the loader reads
`format_version` before the typed parse (a newer file is refused by its number even when its body
no longer parses), migrates v1 files transparently to v2 (empty `extra_uvs` and `uv_seams`,
ADR-14893), refuses unknown fields at any depth (the error names the field), and
`cargo xtask check-formats` hashes the serde shape (`modeling-document` in
`docs/formats/format-hashes.ron`). `regia upgrade-project` rewrites a v1 file to canonical v2 RON,
checks a v2 file and leaves it byte for byte, and reports `no migrator from model.ron vN` for any
other version. Fuzz test `crates/regia_asset_pipeline/tests/fuzz.rs::modeling_document_ron_never_panics`
exercises both v1 migration and v2 round-trips; corpus fixtures live at
`crates/regia_agent/tests/fixtures/format-corpus/modeling-document/v1.ron` and `v2.ron`.

```ron
(
    format_version: 2,
    // Provenance only; a seed is never re-run on load.
    //   Empty
    //   Primitive(shape: Box | RoundedBox | Cylinder | Annulus | Tube | SweepRoundedRect,
    //             size: (x, y, z))          full extents in metres, each finite and > 0
    //   Blockout(group: "arcade")           the editor's brush blockout bake of one group
    //   Asset(asset: "assets/props/crate.glb")
    seed: Primitive(
        shape: Box,
        size: (1.0, 1.0, 1.0),
    ),
    // None before the first explicit export. Else a relative `.glb` path inside `assets/`
    // (no `..`, no backslash); autosave rewrites only this file (spec 127 § 6).
    export: Some("assets/models/crate.glb"),
    mesh: (
        // Object space, metres. Indices below refer to these.
        positions: [
            (-0.5, -0.5, -0.5),
            (0.5, -0.5, -0.5),
            (0.5, 0.5, -0.5),
        ],
        // UV0: empty (no UVs yet) or exactly one per position.
        uvs: [
            (0.0, 0.0),
            (1.0, 0.0),
            (1.0, 1.0),
        ],
        // Counter-clockwise seen from outside; every index < positions.len().
        triangles: [
            (0, 2, 1),
        ],
        // One material slot per triangle, 0..=255.
        materials: [
            0,
        ],
    ),
    // Extra UV channels beyond UV0 (TEXCOORD_1.., up to MAX_UV_CHANNELS - 1 sets).
    // Each entry matches `mesh.positions.len()` and requires `mesh.uvs` to be non-empty.
    extra_uvs: [],
    // Canonical UV seam edges as `[a, b]` vertex index pairs (`a < b`).
    uv_seams: [],
)
```

Normals are never stored: preview and export derive them (spec 127 § 4).

## Rules checked on load

| Rule | Error code |
|---|---|
| `format_version` above 2 | `model_newer_format` ("… is newer than this build reads (version 2): upgrade the engine") |
| `format_version` 0, RON syntax, a missing field, a wrong type, an unknown field (named) | `model_parse_failed` |
| Text larger than 256 MiB; more than 4 000 000 positions or 8 000 000 triangles (`regia_gen::MAX_VERTICES`); more than `MAX_UV_CHANNELS` total UV channels | `model_limit_reached` |
| `uvs` neither empty nor one per position; `extra_uvs` without UV0 or length mismatch; invalid `uv_seams` index or `a == b`; `materials` not one per triangle; an index out of range; a slot above 255; a non-finite position or UV | `model_invalid_input` |
| A `Primitive` size that is not finite and `> 0` on every axis; a blank, over-long (1 024 bytes) or control-character `group`, `asset` or `export`; an `export` outside `assets/` or not a `.glb` | `model_invalid_input` |

The mesh rules are the kernel's (`regia_gen::edit::EditMesh::validate`, spec 127 § 4); the saved
`mesh` struct names the kernel document's fields one for one, so a kernel field added later cannot
change the saved bytes without a version bump of this format.

## Seeds (spec 127 § 5.9)

`seed_primitive(shape, size)` builds a document from the `regia_gen` primitive, centered on the
origin inside the `size` box, one material slot (0), with the primitive's UVs; every shape stays
under 4 096 triangles (`MAX_SEED_TRIANGLES`):

| Shape | Construction | Vertices / triangles |
|---|---|---|
| `Box` | `rounded_box`, radius 0, one quad per face | 24 / 12 |
| `RoundedBox` | `rounded_box`, radius ¼ of the smallest half extent, 8 quads per face edge | 486 / 768 |
| `Cylinder` | `cylinder` along Z, radius the smaller XY half extent, 32 sides, both caps | 134 / 128 |
| `Annulus` | `annulus` in the XY plane, inner radius half the outer, 32 sides | 66 / 64 |
| `Tube` | `tube` along Z, 16 sides, 8 steps | 153 / 256 |
| `SweepRoundedRect` | `sweep_rounded_rect` along Z, corner ¼ of the smaller XY half extent, 4 segments per corner, 8 steps | 189 / 320 |

`seed_from_gltf(asset, path)` reads a glTF or GLB file with the importer's checks: every triangle
primitive of the default scene (else the first scene, else every root node), node world
transforms baked (winding flipped under a mirroring transform), in node order then primitive
order; a triangle's slot is its primitive's glTF material index (0 without one; above 255 is
`model_limit_reached`); UV0 is kept when any primitive has it (zeros on the others). A node with a
skin, a primitive with `JOINTS_n` or `WEIGHTS_n`, or a primitive with morph targets is refused
with `model_skinned_refused`: an edited skinned or morphing mesh cannot round-trip this wave.
